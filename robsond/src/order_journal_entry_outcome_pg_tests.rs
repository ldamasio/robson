//! OS-E on PostgreSQL (OS-E DESIGN-r3 §4): an Entry's outcome under the
//! order-set projection lands without changing any projected value, except
//! the generation's CAS; `not_sent` with a native order of the entry refuses;
//! the SQL guards hold on their own; recovery and interleavings with the
//! native order writer stay coherent.
use std::sync::Arc;

use anyhow::{ensure, Context as _, Result};
use robson_domain::OrderSide;
use robson_exec::{
    order_journal::{JournalBackend, OutcomeRow, VenueOutcome},
    venue::{OrderPhase, VenueOrderRecord},
    venue_ledger::{LegOrderKind, OrderLink, OrderOwner, SeenAt},
};
use rust_decimal::Decimal;
use serde_json::json;

use super::*;
use crate::venue_ledger_store::PgVenueLedger;

const TABLES: [&str; 11] = [
    "generation",
    "sell_intents",
    "sell_orders",
    "sell_legs",
    "sell_symbols",
    "sell_unbound",
    "cancel_members",
    "cancel_groups",
    "cancel_legs",
    "cancel_unbound",
    "cancel_ungroupable",
];

/// Every projected row of the tenant, byte for byte, the generation's
/// `accounting_version` aside (the CAS every write advances).
async fn projection(pool: &PgPool, tenant: Uuid) -> Result<Vec<String>> {
    let mut rows = Vec::new();
    for table in TABLES {
        let sql = format!(
            "SELECT coalesce(string_agg((to_jsonb(t) - 'accounting_version')::text, '|'
                ORDER BY (to_jsonb(t) - 'accounting_version')::text), '')
             FROM public.spot_order_set_{table} t WHERE t.tenant_id = $1"
        );
        rows.push(sqlx::query_scalar(&sql).bind(tenant).fetch_one(pool).await?);
    }
    Ok(rows)
}

async fn cas(pool: &PgPool, g: &JournalGeneration) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT accounting_version FROM spot_order_set_generation WHERE generation_id = $1",
    )
    .bind(g.generation_id)
    .fetch_one(pool)
    .await?)
}

/// The independent oracle (DESIGN §1, r3 test 5): recomputed from source,
/// in one statement, everything an Entry's outcome could move. Every stored
/// CANCEL group's terminal mask (the target native order's terminal proof:
/// leg-owned, on the group's own position, recognized terminal, exact J link,
/// not `not_sent`, kind mapped) and its pending and conflict counts (its
/// members); no member, and no masked target, without its group; and every
/// leg's `cancel_legs` aggregate (active = Σ unmasked pending, conflict = Σ
/// conflict over its groups), a missing row counting as zero.
async fn projection_coherent(pool: &PgPool, g: &JournalGeneration) -> Result<()> {
    let violations: Vec<String> = sqlx::query_scalar(
        "WITH proof AS (
             SELECT o.symbol, o.position_id, o.exchange_order_id AS target_id,
                    coalesce(o.owner = 'leg' AND o.phase = 'terminal'
                        AND o.status IN ('FILLED','CANCELED','EXPIRED','EXPIRED_IN_MATCH','REJECTED')
                        AND (j.position_id, j.client_order_id) = (o.position_id, o.client_order_id)
                        AND NOT j.not_sent
                        AND o.kind = CASE j.kind WHEN 'entry' THEN 'entry' WHEN 'protection' THEN 'stop'
                                                 WHEN 'exit' THEN 'sell' END, false) AS masked
             FROM venue_orders o LEFT JOIN order_intents j ON j.intent_id = o.intent_id
             WHERE (o.tenant_id, o.venue_id, o.account_scope) = ($2, 'binance:spot', $3)
         ), members AS (
             SELECT symbol, position_id, target_id, count(*) FILTER (WHERE pending) AS pending,
                    count(*) FILTER (WHERE conflict) AS conflict
             FROM spot_order_set_cancel_members
             WHERE generation_id = $1 AND position_id IS NOT NULL AND target_id IS NOT NULL
             GROUP BY 1, 2, 3
         ), groups AS (
             SELECT * FROM spot_order_set_cancel_groups WHERE generation_id = $1
         ), legs AS (
             SELECT symbol, position_id,
                    sum(CASE WHEN terminal_mask THEN 0 ELSE pending_count END) AS active,
                    sum(conflict_count) AS conflict
             FROM groups GROUP BY 1, 2
         )
         SELECT 'group ' || grp.target_id FROM groups grp
         LEFT JOIN proof p USING (symbol, position_id, target_id)
         LEFT JOIN members m USING (symbol, position_id, target_id)
         WHERE grp.terminal_mask IS DISTINCT FROM coalesce(p.masked, false)
            OR grp.pending_count <> coalesce(m.pending, 0) OR grp.conflict_count <> coalesce(m.conflict, 0)
         UNION ALL
         SELECT 'member without group ' || m.target_id FROM members m
         LEFT JOIN groups grp USING (symbol, position_id, target_id) WHERE grp.target_id IS NULL
         UNION ALL
         SELECT 'mask without group ' || p.target_id FROM proof p
         LEFT JOIN groups grp USING (symbol, position_id, target_id) WHERE p.masked AND grp.target_id IS NULL
         UNION ALL
         SELECT 'leg ' || l.position_id FROM legs l
         LEFT JOIN spot_order_set_cancel_legs c
           ON (c.generation_id, c.symbol, c.position_id) = ($1, l.symbol, l.position_id)
         WHERE coalesce(c.active_count, 0) <> l.active OR coalesce(c.conflict_count, 0) <> l.conflict",
    )
    .bind(g.generation_id)
    .bind(g.tenant_id)
    .bind(&g.account_scope)
    .fetch_all(pool)
    .await?;
    ensure!(violations.is_empty(), "projection incoherent with its source: {violations:?}");
    Ok(())
}

async fn through_proxy(pool: &PgPool) -> Result<(robson_testkit::db_proxy::DbProxy, PgPool)> {
    let options = pool.connect_options();
    let upstream = tokio::net::lookup_host((options.get_host(), options.get_port()))
        .await?
        .next()
        .context("host")?;
    let proxy = robson_testkit::db_proxy::DbProxy::start(upstream).await?;
    let url = robson_testkit::daemon_process::database_url_through(
        &std::env::var("DATABASE_URL")?,
        proxy.addr(),
        options.get_database().context("db")?,
    )?;
    let proxied = sqlx::postgres::PgPoolOptions::new().max_connections(2).connect(&url).await?;
    Ok((proxy, proxied))
}

fn writer(pool: &PgPool, g: &JournalGeneration) -> PgJournalBackend {
    PgJournalBackend::new(pool, g.tenant_id).with_order_set_projection(g.clone())
}

/// A projected entry born through the strict commit.
async fn born(pool: &PgPool, g: &JournalGeneration) -> Result<JournalBatch> {
    let j = arm(pool, g).await?;
    writer(pool, g).commit(&j).await.map_err(|e| anyhow::anyhow!("birth: {e:?}"))?;
    Ok(j)
}

fn with_outcome(j: &JournalBatch, outcome: OutcomeRow) -> JournalBatch {
    let mut batch = j.clone();
    batch.outcome = Some(outcome);
    batch
}

fn rejected() -> OutcomeRow {
    OutcomeRow {
        venue_outcome: Some(VenueOutcome::Rejected),
        ..OutcomeRow::default()
    }
}

fn uncertain() -> OutcomeRow {
    OutcomeRow {
        uncertain_at: Some(Utc::now()),
        uncertain_generation: Some(1),
        ..OutcomeRow::default()
    }
}

fn not_sent() -> OutcomeRow {
    OutcomeRow { not_sent: true, ..OutcomeRow::default() }
}

fn success(id: &str) -> OutcomeRow {
    OutcomeRow {
        venue_outcome: Some(VenueOutcome::Success),
        venue_evidence: Some(json!({ "orderId": id })),
        ..OutcomeRow::default()
    }
}

/// The entry's native order, through the ledger with the native projection
/// maintained (the real writer), `kind` and `side` as given.
async fn native(
    pool: &PgPool,
    g: &JournalGeneration,
    j: &JournalBatch,
    id: &str,
    kind: LegOrderKind,
    terminal: bool,
) -> Result<()> {
    let side = if kind == LegOrderKind::Entry {
        OrderSide::Buy
    } else {
        OrderSide::Sell
    };
    let record = VenueOrderRecord {
        exchange_order_id: id.into(),
        client_order_id: j.intent.client_order_id.clone(),
        orig_client_order_id: None,
        symbol: SYMBOL.into(),
        side,
        order_type: "MARKET".into(),
        protection_kind: None,
        status: if terminal { "FILLED" } else { "NEW" }.into(),
        phase: if terminal {
            OrderPhase::Terminal
        } else {
            OrderPhase::Live
        },
        orig_qty: Decimal::ONE,
        executed_qty: if terminal {
            Decimal::ONE
        } else {
            Decimal::ZERO
        },
        cumulative_quote_qty: None,
        stop_price: None,
        expiry_reason: None,
        transact_time_ms: None,
        time_ms: None,
        update_time_ms: None,
        working_time_ms: None,
    };
    let link = OrderLink {
        venue: VenueId::new(VenueId::BINANCE_SPOT),
        account_scope: g.account_scope.clone(),
        owner: OrderOwner::Leg {
            intent_id: j.intent.intent_id,
            position_id: j.intent.position_id.context("position")?,
            kind,
        },
        client_order_id: j.intent.client_order_id.clone(),
    };
    PgVenueLedger::new(pool, g.tenant_id)
        .with_native_order_set_projection(g.clone())
        .record_order(&record, &link, SeenAt {
            at: Utc::now(),
            clock: None,
            capture: None,
        })
        .await
        .map_err(|e| anyhow::anyhow!("native {id}: {e:?}"))?;
    Ok(())
}

/// A pending cancel member targeting `target` on `j`'s leg, with its group's
/// counts (the projection's own shape, written as the grouped-cancel fixtures
/// write it).
async fn pending_cancel(
    pool: &PgPool,
    g: &JournalGeneration,
    j: &JournalBatch,
    target: &str,
) -> Result<()> {
    let position = j.intent.position_id.context("position")?;
    sqlx::query(
        "INSERT INTO spot_order_set_cancel_members
             (tenant_id,venue_id,account_scope,generation_id,intent_id,symbol,position_id,target_id,pending,conflict)
         VALUES ($1,'binance:spot',$2,$3,$4,$5,$6,$7,true,false)",
    )
    .bind(g.tenant_id).bind(&g.account_scope).bind(g.generation_id).bind(Uuid::now_v7())
    .bind(SYMBOL).bind(position).bind(target)
    .execute(pool).await?;
    sqlx::query(
        "INSERT INTO spot_order_set_cancel_groups
             (tenant_id,venue_id,account_scope,generation_id,symbol,position_id,target_id,pending_count,conflict_count,terminal_mask)
         VALUES ($1,'binance:spot',$2,$3,$4,$5,$6,1,0,false)
         ON CONFLICT (tenant_id,venue_id,account_scope,generation_id,symbol,position_id,target_id)
         DO UPDATE SET pending_count = spot_order_set_cancel_groups.pending_count + 1",
    )
    .bind(g.tenant_id).bind(&g.account_scope).bind(g.generation_id)
    .bind(SYMBOL).bind(position).bind(target)
    .execute(pool).await?;
    // The leg's aggregate: an unmasked group's pending member is active.
    sqlx::query(
        "INSERT INTO spot_order_set_cancel_legs
             (tenant_id,venue_id,account_scope,generation_id,symbol,position_id,active_count,conflict_count)
         SELECT $1,'binance:spot',$2,$3,$4,$5,CASE WHEN grp.terminal_mask THEN 0 ELSE 1 END,0
         FROM spot_order_set_cancel_groups grp
         WHERE (grp.generation_id, grp.symbol, grp.position_id, grp.target_id) = ($3, $4, $5, $6)
         ON CONFLICT (tenant_id,venue_id,account_scope,generation_id,symbol,position_id)
         DO UPDATE SET active_count = spot_order_set_cancel_legs.active_count + EXCLUDED.active_count",
    )
    .bind(g.tenant_id).bind(&g.account_scope).bind(g.generation_id)
    .bind(SYMBOL).bind(position).bind(target)
    .execute(pool).await?;
    Ok(())
}

/// Tests 1 and 1b: success, rejected and uncertain outcomes on entries with
/// and without native orders, on terminal orders targeted by populated CANCEL
/// groups, beside an unrelated group, and on the Entry a mismatched SELL row
/// names: every lands; nothing projected changes but the CAS, by one each.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires isolated PostgreSQL DATABASE_URL"]
async fn projected_entry_outcomes_land_without_changing_the_projection(pool: PgPool) -> Result<()> {
    let _clock = native_clock(&pool).await?;
    let g = seed_entry_generation(&pool).await?;
    let bystander = born(&pool, &g).await?;
    pending_cancel(&pool, &g, &bystander, "7100999").await?;
    let store = writer(&pool, &g);
    let mut cases = Vec::new();
    for (n, outcome) in [rejected(), uncertain(), success("x")].into_iter().enumerate() {
        // A recognized terminal entry order, targeted by a pending cancel.
        let j = born(&pool, &g).await?;
        let id = format!("71000{n}");
        native(&pool, &g, &j, &id, LegOrderKind::Entry, true).await?;
        pending_cancel(&pool, &g, &j, &id).await?;
        cases.push((j, outcome));
    }
    for outcome in [rejected(), uncertain()] {
        // No native order.
        cases.push((born(&pool, &g).await?, outcome.clone()));
        // The Entry a mismatched native SELL row (kind sell) names.
        let j = born(&pool, &g).await?;
        native(&pool, &g, &j, &format!("71100{}", cases.len()), LegOrderKind::Sell, false).await?;
        cases.push((j, outcome));
    }
    projection_coherent(&pool, &g).await?;
    for (j, outcome) in &cases {
        let before = (projection(&pool, g.tenant_id).await?, cas(&pool, &g).await?);
        store
            .commit(&with_outcome(j, outcome.clone()))
            .await
            .map_err(|e| anyhow::anyhow!("{outcome:?}: {e:?}"))?;
        let after = (projection(&pool, g.tenant_id).await?, cas(&pool, &g).await?);
        ensure!(after.0 == before.0, "{outcome:?}: the projection changed");
        ensure!(after.1 == before.1 + 1, "{outcome:?}: the CAS advanced once");
    }
    projection_coherent(&pool, &g).await
}

/// Test 1b (a) and (b): native maintenance after a rejection. A rejected
/// entry's order recorded terminal afterwards masks its group; re-running
/// the native maintenance on an already rejected entry's terminal order (in a
/// transaction rolled back) leaves the mask and counts as they are. A mask
/// that also read `rejected` fails both.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires isolated PostgreSQL DATABASE_URL"]
async fn native_maintenance_after_a_rejection_keeps_the_mask(pool: PgPool) -> Result<()> {
    let _clock = native_clock(&pool).await?;
    let g = seed_entry_generation(&pool).await?;
    let store = writer(&pool, &g);
    // (a) Rejected first, then the native order recorded terminal.
    let first = born(&pool, &g).await?;
    store
        .commit(&with_outcome(&first, rejected()))
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    native(&pool, &g, &first, "7200001", LegOrderKind::Entry, true).await?;
    let mask: bool = sqlx::query_scalar(
        "SELECT terminal_mask FROM spot_order_set_cancel_groups WHERE generation_id = $1 AND target_id = '7200001'",
    )
    .bind(g.generation_id)
    .fetch_one(&pool)
    .await?;
    ensure!(mask, "a rejected entry's terminal order still masks its group");
    projection_coherent(&pool, &g).await?;
    // (b) The native maintenance itself, on the already rejected entry's
    // terminal order, its group populated with a pending cancel, in a
    // transaction rolled back: it accepts and moves nothing. A mask (prior or
    // next) that read `rejected` refuses or unmasks.
    pending_cancel(&pool, &g, &first, "7200001").await?;
    projection_coherent(&pool, &g).await?;
    let before = projection(&pool, g.tenant_id).await?;
    let mut tx = pool.begin().await?;
    let version: i64 = sqlx::query_scalar(
        "UPDATE accounting_state SET version = version + 1 WHERE tenant_id = $1 AND venue_id = 'binance:spot' RETURNING version",
    )
    .bind(g.tenant_id)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE spot_order_set_generation SET accounting_version = $2 - 1 WHERE generation_id = $1",
    )
    .bind(g.generation_id)
    .bind(version)
    .execute(&mut *tx)
    .await?;
    let maintenance = concat!(
        include_str!("spot_order_set_store/order_source.sql"),
        include_str!("spot_order_set_store/order_sell.sql"),
        include_str!("spot_order_set_store/order_cancel.sql"),
        include_str!("spot_order_set_store/order_write.sql"),
    );
    let advanced: Option<i64> = sqlx::query_scalar(maintenance)
        .bind(g.tenant_id)
        .bind(&g.account_scope)
        .bind(g.generation_id)
        .bind(g.process_epoch)
        .bind(g.source_audit_id)
        .bind(version)
        .bind(SYMBOL)
        .bind("7200001")
        .bind(true)
        .bind("leg")
        .bind(first.intent.intent_id)
        .bind(first.intent.position_id)
        .bind("entry")
        .bind("terminal")
        .bind("FILLED")
        .fetch_optional(&mut *tx)
        .await?;
    ensure!(advanced == Some(version), "the maintenance accepts: {advanced:?}");
    let mut during = Vec::new();
    for table in TABLES {
        let sql = format!(
            "SELECT coalesce(string_agg((to_jsonb(t) - 'accounting_version')::text, '|'
                ORDER BY (to_jsonb(t) - 'accounting_version')::text), '')
             FROM public.spot_order_set_{table} t WHERE t.tenant_id = $1"
        );
        during.push(
            sqlx::query_scalar::<_, String>(&sql)
                .bind(g.tenant_id)
                .fetch_one(&mut *tx)
                .await?,
        );
    }
    tx.rollback().await?;
    ensure!(during == before, "the maintenance moved nothing");
    projection_coherent(&pool, &g).await
}

/// Test 2: `not_sent` without a native order lands, the projection unchanged.
/// Test 3: `not_sent` with a native order of the entry refuses, nothing
/// written.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires isolated PostgreSQL DATABASE_URL"]
async fn projected_entry_not_sent_lands_only_without_a_native_order(pool: PgPool) -> Result<()> {
    let _clock = native_clock(&pool).await?;
    let g = seed_entry_generation(&pool).await?;
    let store = writer(&pool, &g);
    let unsent = born(&pool, &g).await?;
    let before = (projection(&pool, g.tenant_id).await?, cas(&pool, &g).await?);
    store
        .commit(&with_outcome(&unsent, not_sent()))
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    ensure!(projection(&pool, g.tenant_id).await? == before.0);
    ensure!(cas(&pool, &g).await? == before.1 + 1);
    let sent = born(&pool, &g).await?;
    native(&pool, &g, &sent, "7300001", LegOrderKind::Entry, true).await?;
    let before = (projection(&pool, g.tenant_id).await?, cas(&pool, &g).await?);
    let refused = store.commit(&with_outcome(&sent, not_sent())).await;
    ensure!(matches!(refused, Err(CommitFailure::Known(_))), "{refused:?}");
    ensure!((projection(&pool, g.tenant_id).await?, cas(&pool, &g).await?) == before);
    let stored: bool =
        sqlx::query_scalar("SELECT not_sent FROM order_intents WHERE intent_id = $1")
            .bind(sent.intent.intent_id)
            .fetch_one(&pool)
            .await?;
    ensure!(!stored, "nothing written");
    Ok(())
}

/// Test 4 and 8: an outcome needs the current admission's replay (a birth
/// carrying an outcome refuses); a batch without an outcome and a native
/// edge still refuses.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires isolated PostgreSQL DATABASE_URL"]
async fn an_outcome_needs_the_admissions_replay(pool: PgPool) -> Result<()> {
    let _clock = native_clock(&pool).await?;
    let g = seed_entry_generation(&pool).await?;
    let store = writer(&pool, &g);
    let birth = arm(&pool, &g).await?;
    let refused = store.commit(&with_outcome(&birth, rejected())).await;
    ensure!(
        matches!(refused, Err(CommitFailure::Known(_))),
        "a birth with an outcome: {refused:?}"
    );
    let j = born(&pool, &g).await?;
    native(&pool, &g, &j, "7400001", LegOrderKind::Entry, false).await?;
    let refused = store.commit(&j).await;
    ensure!(
        matches!(refused, Err(CommitFailure::Known(_))),
        "no outcome, native edge: {refused:?}"
    );
    Ok(())
}

/// Tests 6 and 7: journal_entry.sql's guards on their own, the Rust pre-read
/// bypassed, each in a transaction rolled back.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires isolated PostgreSQL DATABASE_URL"]
async fn the_entry_statement_guards_hold_on_their_own(pool: PgPool) -> Result<()> {
    let _clock = native_clock(&pool).await?;
    let g = seed_entry_generation(&pool).await?;
    let store = writer(&pool, &g);
    let with_native = born(&pool, &g).await?;
    native(&pool, &g, &with_native, "7600001", LegOrderKind::Entry, true).await?;
    let outcome_free = born(&pool, &g).await?;
    store
        .commit(&with_outcome(&outcome_free, rejected()))
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    // Each probe: (J, the source change made first, $12, whether a row comes back).
    let probes: [(&JournalBatch, &str, bool, bool); 4] = [
        // not_sent with a native edge: refused whatever $12.
        (
            &with_native,
            "UPDATE order_intents SET not_sent = true WHERE intent_id = $1",
            true,
            false,
        ),
        // No outcome declared and a native edge: refused.
        (&with_native, "SELECT $1", false, false),
        // A persisted outcome replayed without one ($12 false): refused.
        (&outcome_free, "SELECT $1", false, false),
        // The same with $12 true: lands.
        (&outcome_free, "SELECT $1", true, true),
    ];
    for (j, change, outcome, lands) in probes {
        let mut tx = pool.begin().await?;
        sqlx::query(change).bind(j.intent.intent_id).execute(&mut *tx).await?;
        let version: i64 = sqlx::query_scalar(
            "UPDATE accounting_state SET version = version + 1 WHERE tenant_id = $1 AND venue_id = 'binance:spot' RETURNING version",
        )
        .bind(g.tenant_id)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query("UPDATE spot_order_set_generation SET accounting_version = $2 - 1 WHERE generation_id = $1")
            .bind(g.generation_id)
            .bind(version)
            .execute(&mut *tx)
            .await?;
        let admission =
            j.balance.as_ref().and_then(|b| b.admission.as_ref()).context("admission")?;
        let row = crate::spot_order_set_store::maintain_entry_admission(
            &mut tx,
            &g,
            version,
            &j.intent,
            &admission.symbol,
            false,
            outcome,
        )
        .await?;
        ensure!(row.is_some() == lands, "{change} outcome={outcome}: {row:?}");
        tx.rollback().await?;
    }
    Ok(())
}

/// Test 9: recovery. A stale generation refuses the outcome's whole
/// transaction (no outcome, no CAS); a lost COMMIT acknowledgement leaves the
/// outcome durable and its exact replay advances the CAS once more.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires isolated PostgreSQL DATABASE_URL"]
async fn an_outcome_commit_is_atomic_and_replayable(pool: PgPool) -> Result<()> {
    let _clock = native_clock(&pool).await?;
    let g = seed_entry_generation(&pool).await?;
    let store = writer(&pool, &g);
    let j = born(&pool, &g).await?;
    sqlx::query("UPDATE spot_order_set_generation SET accounting_version = accounting_version - 1 WHERE generation_id = $1")
        .bind(g.generation_id)
        .execute(&pool)
        .await?;
    let refused = store.commit(&with_outcome(&j, rejected())).await;
    ensure!(matches!(refused, Err(CommitFailure::Known(_))), "{refused:?}");
    let outcome: Option<String> =
        sqlx::query_scalar("SELECT venue_outcome FROM order_intents WHERE intent_id = $1")
            .bind(j.intent.intent_id)
            .fetch_one(&pool)
            .await?;
    ensure!(outcome.is_none(), "the outcome rolled back with the CAS");
    sqlx::query("UPDATE spot_order_set_generation g SET accounting_version = a.version FROM accounting_state a WHERE (a.tenant_id, a.venue_id) = (g.tenant_id, g.venue_id) AND g.generation_id = $1")
        .bind(g.generation_id)
        .execute(&pool)
        .await?;
    let (proxy, proxied) = through_proxy(&pool).await?;
    let lossy = PgJournalBackend::new(&proxied, g.tenant_id).with_order_set_projection(g.clone());
    let before = cas(&pool, &g).await?;
    proxy.set_mode(robson_testkit::db_proxy::ProxyMode::DropCommitAckOf("venue_outcome"));
    let lost = lossy.commit(&with_outcome(&j, rejected())).await;
    ensure!(matches!(lost, Err(CommitFailure::Uncertain(_))), "{lost:?}");
    let durable: Option<String> =
        sqlx::query_scalar("SELECT venue_outcome FROM order_intents WHERE intent_id = $1")
            .bind(j.intent.intent_id)
            .fetch_one(&pool)
            .await?;
    ensure!(
        durable.as_deref() == Some("rejected"),
        "the lost-ACK outcome landed: {durable:?}"
    );
    ensure!(cas(&pool, &g).await? == before + 1, "with its one CAS");
    store
        .commit(&with_outcome(&j, rejected()))
        .await
        .map_err(|e| anyhow::anyhow!("replay: {e:?}"))?;
    ensure!(cas(&pool, &g).await? == before + 2, "the exact replay advances once more");
    projection_coherent(&pool, &g).await?;

    // The journal: a refused entry's not_sent outcome whose COMMIT answer is
    // lost stays queued and proven unsent; the retry pass lands its replay and
    // retires it; a restarted journal holds nothing and the row is durable.
    use robson_exec::order_journal::{
        EntryDecision, IntentSpec, OrderJournal, DEFAULT_ACCOUNT_SCOPE,
    };
    // The journal's own scope needs its own generation (another tenant).
    let g = seed_generation_for(&pool, DEFAULT_ACCOUNT_SCOPE).await?;
    sqlx::query("UPDATE spot_order_set_generation SET position_hints_complete = true WHERE generation_id = $1")
        .bind(g.generation_id)
        .execute(&pool)
        .await?;
    let template = arm(&pool, &g).await?;
    let mut admission = template.balance.unwrap().admission.unwrap().as_ref().clone();
    admission.decided_month = {
        use chrono::Datelike as _;
        Utc::now().date_naive().with_day(1).unwrap()
    };
    let version: i64 = sqlx::query_scalar(
        "SELECT version FROM accounting_state WHERE tenant_id = $1 AND venue_id = 'binance:spot'",
    )
    .bind(g.tenant_id)
    .fetch_one(&pool)
    .await?;
    let journal = Arc::new(
        OrderJournal::new(
            Arc::new(
                PgJournalBackend::new(&proxied, g.tenant_id)
                    .with_balance_account(true)
                    .with_order_set_projection(g.clone()),
            ),
            &VenueId::new(VenueId::BINANCE_SPOT),
        )
        .with_balance_account(true)
        .with_one_attempt_per_client_id(true),
    );
    proxy.set_mode(robson_testkit::db_proxy::ProxyMode::Pass);
    let op = journal.begin_operation();
    let intent = op
        .scope(async {
            let intent = journal
                .open_balance_entry(
                    IntentSpec {
                        position_id: Some(admission.position_id),
                        kind: IntentKind::Entry,
                        client_order_id: format!("os-e-lost-{}", Uuid::now_v7().simple()),
                        cancels_order_id: None,
                        params: json!({ "symbol": SYMBOL }),
                    },
                    admission,
                    EntryDecision { version, generation: 0 },
                )
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            ensure!(journal.authorize_entry_send(&intent).await.is_err(), "unbound refuses");
            proxy.set_mode(robson_testkit::db_proxy::ProxyMode::DropCommitAckOf("not_sent"));
            journal.finish_failed(&intent).await;
            ensure!(journal.retry_set_depth() == 1, "queued after the lost answer");
            ensure!(journal.proven_unsent() == [intent.intent_id()], "still excluded");
            proxy.set_mode(robson_testkit::db_proxy::ProxyMode::Pass);
            journal.flush_pending().await;
            ensure!(journal.retry_set_depth() == 0, "the replay landed");
            ensure!(journal.proven_unsent().is_empty(), "retired once acknowledged");
            Ok::<_, anyhow::Error>(intent)
        })
        .await?;
    let not_sent: bool =
        sqlx::query_scalar("SELECT not_sent FROM order_intents WHERE intent_id = $1")
            .bind(intent.intent_id())
            .fetch_one(&pool)
            .await?;
    ensure!(not_sent, "durable not_sent");
    let restarted = OrderJournal::new(
        Arc::new(PgJournalBackend::new(&pool, g.tenant_id).with_balance_account(true)),
        &VenueId::new(VenueId::BINANCE_SPOT),
    );
    ensure!(restarted.proven_unsent().is_empty() && restarted.retry_set_depth() == 0);
    projection_coherent(&pool, &g).await
}

/// Test 10: generated interleavings (seeded) of an entry's outcome commit and
/// its native order's recording, two connections: either order, or
/// concurrently; afterwards the source and the projection agree and a
/// refused write changed nothing.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires isolated PostgreSQL DATABASE_URL"]
async fn outcome_and_native_writer_interleavings_stay_coherent(pool: PgPool) -> Result<()> {
    let _clock = native_clock(&pool).await?;
    let g = seed_entry_generation(&pool).await?;
    let store = Arc::new(writer(&pool, &g));
    let mut seed: u64 = 0x5eed_0e5e;
    for round in 0..12_u32 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let j = born(&pool, &g).await?;
        let id = format!("75{round:05}");
        let outcome = if seed & 1 == 0 {
            rejected()
        } else {
            success(&id)
        };
        let yields = (seed >> 8) % 4;
        let first = async {
            for _ in 0..yields {
                tokio::task::yield_now().await;
            }
            store.commit(&with_outcome(&j, outcome.clone())).await
        };
        let second = native(&pool, &g, &j, &id, LegOrderKind::Entry, (seed >> 4) & 1 == 0);
        let (committed, recorded) = tokio::join!(first, second);
        // Both serialize on the accounting row; a CAS race refuses one whole,
        // which the caller retries.
        if committed.is_err() {
            store
                .commit(&with_outcome(&j, outcome))
                .await
                .map_err(|e| anyhow::anyhow!("retry: {e:?}"))?;
        }
        if recorded.is_err() {
            native(&pool, &g, &j, &id, LegOrderKind::Entry, (seed >> 4) & 1 == 0).await?;
        }
        projection_coherent(&pool, &g).await?;
    }
    Ok(())
}
