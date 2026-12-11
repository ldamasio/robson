//! C-3 PostgreSQL 16 proofs (C3-DESIGN-r5 §2, §3). Fixture rows are
//! written directly (8m's, 8l-3's, 8p-2's, 8p-5's and 8p-7's writers);
//! `first_reset`'s rig is shared. A crash at `BOUNDARY_AFTER_RECAL_APPEND` is
//! the append alone, as the reset's own proof does; a durable suspension of
//! "another process" is its committed row, which this process never loaded.
use anyhow::{ensure, Result};
use chrono::TimeDelta;
use robson_testkit::db_proxy::ProxyMode;
use rust_decimal_macros::dec;
use sqlx::PgPool;

use super::super::*;
use crate::boundary::first_reset::tests::{self as fr, Rig, ASSETS, JANUARY_STREAM, SLOW_COMMIT};

fn later(minutes: i64) -> DateTime<Utc> {
    fr::now() + TimeDelta::minutes(minutes)
}

fn registry() -> (EventStreams, OrderJournal) {
    (EventStreams::default(), OrderJournal::unpersisted())
}

fn scope() -> Scope<'static> {
    Scope { venue: fr::SPOT, year: 2027, number: 1 }
}

async fn publish_at(rig: &Rig, pool: &PgPool, at: DateTime<Utc>) -> Result<Publication, Failure> {
    let (streams, journal) = registry();
    publish(pool, &rig.accounting, &streams, &journal, fr::january(), at, ASSETS).await
}

fn refused<T: std::fmt::Debug>(result: Result<T, Failure>) -> Refusal {
    let error = result.expect_err("a refusal");
    match error.downcast::<Refusal>() {
        Ok(refusal) => *refusal,
        Err(error) => panic!("not a publication refusal: {error}"),
    }
}

fn reset_refused<T: std::fmt::Debug>(result: Result<T, Failure>) -> first_reset::Refusal {
    let error = result.expect_err("a refusal");
    match error.downcast::<first_reset::Refusal>() {
        Ok(refusal) => *refusal,
        Err(error) => panic!("not a first reset refusal: {error}"),
    }
}

/// Revision `n` completed after a reopening of revision n - 1: quote_B 1805
/// on the cutover anchor (so `E(B)` still qualifies), `basis` (never above
/// the previous one), Σ D_B `risk`, the zero digest.
async fn revise(rig: &Rig, pool: &PgPool, n: i32, basis: Decimal, risk: Decimal) -> Result<()> {
    let seq = n - 1;
    sqlx::query("INSERT INTO boundary_reopenings (tenant_id,venue_id,month,reopen_seq,from_revision,detected_at,cause,revision_d_fills,revision_d_flows,revision_d_legs,observed_d_fills,observed_d_flows,observed_d_legs,evidence_ids)
        VALUES ($1,'binance:spot',$2,$3,$3,$4,'impaired',0,0,0,0,0,0,'[]')")
        .bind(rig.tenant).bind(fr::january()).bind(seq).bind(fr::b() + TimeDelta::minutes(10 * i64::from(n)))
        .execute(pool).await?;
    sqlx::query(
        "UPDATE boundary_snapshots SET state = 'reopened', reopen_count = $2 WHERE tenant_id = $1",
    )
    .bind(rig.tenant)
    .bind(seq)
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO boundary_snapshot_revisions (tenant_id,venue_id,month,revision,as_of,anchor_id,anchor_as_of,quote_b,mark_price,mark_kline_open_time,mark_kline_close_time,floor_total,downside_total,basis,carried_count,budget_model,completed_version,evidence_hash,d_fills,d_flows,d_legs,reason,reopen_seq,computed_at,computed_clock_sample_id,computed_clock_wall_delta_ms,computed_clock_mono_delta_ms,computed_clock_verdict)
        VALUES ($1,'binance:spot',$2,$7,$3,$4,$5,1805,97000.5,$3-interval '60 s',$3-interval '1 ms',$8-1805,$9,$8,0,'net_from_start_non_expanding_v1',1,repeat('0',64),0,0,0,'reopened',$10,$3+interval '2 minutes',$6,0,0,'valid')")
        .bind(rig.tenant).bind(fr::january()).bind(fr::b()).bind(rig.anchor).bind(fr::cut()).bind(rig.sample)
        .bind(n).bind(basis).bind(risk).bind(seq)
        .execute(pool).await?;
    sqlx::query(
        "UPDATE boundary_snapshots SET state = 'complete', revision = $2, effective_basis = $3, \
         completed_at = $4 WHERE tenant_id = $1",
    )
    .bind(rig.tenant)
    .bind(n)
    .bind(basis)
    .bind(fr::b() + TimeDelta::minutes(10 * i64::from(n) + 1))
    .execute(pool)
    .await?;
    Ok(())
}

/// January completed at revision 1 and its first reset published.
async fn reset_published(pool: &PgPool) -> Result<Rig> {
    let rig = Rig::new(pool).await?;
    rig.complete(pool, (0, 0, 0)).await?;
    let first = publish_at(&rig, pool, fr::now()).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    ensure!(first.outcome == Outcome::ResetAppended, "{first:?}");
    Ok(rig)
}

/// The view's step, read directly.
async fn step_now(rig: &Rig, pool: &PgPool) -> Result<Step> {
    let row = view(pool, &rig.accounting, &scope(), fr::january(), JANUARY_STREAM, fr::command())
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(classify_publication(row.as_ref(), &scope())?)
}

/// The recalibration owed by revision `revision` from `chain`.
fn recal_input(revision: i32, chain: Chain, at: DateTime<Utc>) -> Recal<'static> {
    Recal {
        month: fr::january(),
        revision,
        stream: JANUARY_STREAM,
        now: at,
        assets: ASSETS,
        chain,
        pointer_receipt: (!chain.at_reset()).then(|| scope().receipt(chain.pointer_id)),
    }
}

/// The recalibration the view owes, appended alone, as a crash at
/// `BOUNDARY_AFTER_RECAL_APPEND` leaves it.
async fn recal_alone(rig: &Rig, pool: &PgPool) -> Result<Appended, Failure> {
    let Step::AppendRecal { revision, chain, .. } = step_now(rig, pool).await? else {
        return Err("no recalibration owed".into());
    };
    append_recal(pool, &rig.accounting, &scope(), &recal_input(revision, chain, later(1))).await
}

/// Everything a boundary write could move: the tenant's events, the
/// pointers, monthly_state, the receipts, the accounting version and the
/// suspensions.
async fn everything(rig: &Rig, pool: &PgPool) -> Result<String> {
    let events: Vec<(String, Option<Uuid>)> = sqlx::query_as(
        "SELECT event_type, command_id FROM event_log WHERE tenant_id = $1 ORDER BY seq",
    )
    .bind(rig.tenant)
    .fetch_all(pool)
    .await?;
    let receipts: Vec<(String, i64)> = sqlx::query_as(
        "SELECT projection_name, last_seq FROM projection_checkpoints WHERE tenant_id = $1 \
         ORDER BY projection_name",
    )
    .bind(rig.tenant)
    .fetch_all(pool)
    .await?;
    let suspensions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM stream_suspensions WHERE tenant_id = $1")
            .bind(rig.tenant)
            .fetch_one(pool)
            .await?;
    Ok(format!(
        "{events:?} {:?} {:?} {receipts:?} v{} s{suspensions}",
        rig.pointers(pool).await?,
        fr::month_row(pool).await?,
        rig.version(pool).await?,
    ))
}

/// The tenant's stored recalibrations: previous, new, carried risk, command
/// id.
async fn recals(
    rig: &Rig,
    pool: &PgPool,
) -> Result<Vec<(Decimal, Decimal, Decimal, Option<Uuid>)>> {
    Ok(sqlx::query_as(
        "SELECT (payload->>'previous_capital_base')::numeric, \
         (payload->>'new_capital_base')::numeric, (payload->>'carried_risk')::numeric, \
         command_id FROM event_log WHERE tenant_id = $1 \
         AND event_type = 'capital_base_recalibrated' ORDER BY seq",
    )
    .bind(rig.tenant)
    .fetch_all(pool)
    .await?)
}

async fn receipt_count(rig: &Rig, pool: &PgPool) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM projection_checkpoints WHERE tenant_id = $1 \
         AND projection_name LIKE 'boundary_publication:%'",
    )
    .bind(rig.tenant)
    .fetch_one(pool)
    .await?)
}

fn month(base: Decimal, risk: Decimal) -> Option<(Decimal, Decimal, Option<DateTime<Utc>>)> {
    Some((base, risk, Some(fr::stamp())))
}

/// Another process's committed suspension of `stream`.
async fn suspend_durably(pool: &PgPool, tenant: Uuid, stream: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO stream_suspensions (suspension_id, tenant_id, stream_key, stream_kind, \
         month, error, suspended_at) VALUES ($1, $2, $3, 'system', '2027-01-01', \
         'another process', now())",
    )
    .bind(Uuid::now_v7())
    .bind(tenant)
    .bind(stream)
    .execute(pool)
    .await?;
    Ok(())
}

fn recal_id(n: i32) -> Option<Uuid> {
    Some(recal_command_id(fr::SPOT, 2027, 1, n))
}

/// The recalibration of revision 2 lands once: appended under its command
/// id with the pointer moved to (2, 1700), applied with its receipt, each
/// transaction one bump. Repeated, before and after a restart, it is
/// carried and moves nothing; the broadcast basis is the pointer's.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn recalibration_lands_once_per_revision(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = reset_published(&pool).await?;
    ensure!(rig.version(&pool).await? == 2);
    revise(&rig, &pool, 2, dec!(1700), dec!(5)).await?;
    let published = publish_at(&rig, &pool, later(1)).await.unwrap();
    let expected = Publication {
        outcome: Outcome::RecalAppended(2),
        basis: Some(dec!(1700)),
    };
    ensure!(published == expected, "{published:?}");
    ensure!(recals(&rig, &pool).await? == [(dec!(1805), dec!(1700), dec!(5), recal_id(2))]);
    let pointers = (Some(1), Some(dec!(1805)), Some(2), Some(dec!(1700)));
    ensure!(rig.pointers(&pool).await? == pointers);
    ensure!(fr::month_row(&pool).await? == month(dec!(1700), dec!(5)));
    ensure!(receipt_count(&rig, &pool).await? == 1);
    ensure!(rig.version(&pool).await? == 4, "the append and the apply bump once each");
    let settled = everything(&rig, &pool).await?;
    for at in [later(2), later(3)] {
        let again = publish_at(&rig, &pool, at).await.unwrap();
        let carried = Publication {
            outcome: Outcome::Reflected,
            basis: Some(dec!(1700)),
        };
        ensure!(again == carried, "{again:?}");
    }
    ensure!(everything(&rig, &pool).await? == settled);
    Ok(())
}

/// A later revision with the same basis owes no recalibration.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn no_recalibration_when_the_base_already_matches(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = reset_published(&pool).await?;
    revise(&rig, &pool, 2, dec!(1805), dec!(0)).await?;
    let settled = everything(&rig, &pool).await?;
    let again = publish_at(&rig, &pool, later(1)).await.unwrap();
    ensure!(again.outcome == Outcome::Reflected, "{again:?}");
    ensure!(everything(&rig, &pool).await? == settled);
    Ok(())
}

/// An append over a revision the snapshot no longer has, or from a pointer
/// that moved, rolls back with nothing appended or bumped.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn append_for_a_stale_revision_writes_nothing(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = reset_published(&pool).await?;
    revise(&rig, &pool, 2, dec!(1700), dec!(5)).await?;
    let Step::AppendRecal { chain, .. } = step_now(&rig, &pool).await? else {
        anyhow::bail!("a recalibration is owed");
    };
    revise(&rig, &pool, 3, dec!(1650), dec!(5)).await?;
    let settled = everything(&rig, &pool).await?;
    for (revision, pointer) in [(2, chain.pointer), (3, 2)] {
        let recal = Recal {
            pointer_receipt: None,
            ..recal_input(revision, Chain { pointer, ..chain }, later(1))
        };
        let stale = refused(append_recal(&pool, &rig.accounting, &scope(), &recal).await);
        ensure!(matches!(stale, Refusal::Stale { .. }), "{stale}");
    }
    ensure!(everything(&rig, &pool).await? == settled);
    Ok(())
}

/// A crash at `BOUNDARY_AFTER_RECAL_APPEND`: the event and the pointer are
/// committed, the month is not recalibrated. After a restart the poll
/// applies that one event once, with its receipt; nothing is appended again.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn recal_appended_before_a_crash_is_applied_on_restart(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = reset_published(&pool).await?;
    revise(&rig, &pool, 2, dec!(1700), dec!(5)).await?;
    recal_alone(&rig, &pool).await.unwrap();
    ensure!(fr::month_row(&pool).await? == month(dec!(1805), dec!(0)));
    ensure!(receipt_count(&rig, &pool).await? == 0);
    let healed = publish_at(&rig, &pool, later(2)).await.unwrap();
    ensure!(healed.outcome == Outcome::RecalHealed(2), "{healed:?}");
    ensure!(fr::month_row(&pool).await? == month(dec!(1700), dec!(5)));
    ensure!(recals(&rig, &pool).await?.len() == 1);
    ensure!(receipt_count(&rig, &pool).await? == 1);
    ensure!(rig.version(&pool).await? == 4);
    let again = publish_at(&rig, &pool, later(3)).await.unwrap();
    ensure!(again.outcome == Outcome::Reflected);
    ensure!(rig.version(&pool).await? == 4);
    Ok(())
}

/// The recalibration append's `COMMIT` answer lost: the deadline retires the
/// connection, no apply runs, nothing is suspended. The next view finds the
/// moved pointer and heals; nothing is appended twice.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_lost_recal_append_ack_is_resolved_by_the_next_view(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = reset_published(&pool).await?;
    revise(&rig, &pool, 2, dec!(1700), dec!(5)).await?;
    for sql in SLOW_COMMIT {
        sqlx::query(sql).execute(&pool).await?;
    }
    let (proxy, proxied) = fr::through_proxy(&pool).await?;
    let (streams, journal) = registry();
    let commits = proxy.stats().commits;
    let lose_answers = async {
        while proxy.stats().commits == commits {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        proxy.set_mode(ProxyMode::Blackhole);
    };
    let publication =
        publish(&proxied, &rig.accounting, &streams, &journal, fr::january(), later(1), ASSETS);
    let ((), late) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(lose_answers, publication)
    })
    .await?;
    let late = late.unwrap_err().to_string();
    ensure!(late.contains("deadline has elapsed"), "{late}");
    ensure!(!streams.is_suspended(JANUARY_STREAM), "no apply ran");
    proxy.set_mode(ProxyMode::Pass);
    ensure!(rig.pointers(&pool).await?.2 == Some(2), "the commit landed");
    ensure!(fr::month_row(&pool).await? == month(dec!(1805), dec!(0)));
    let healed = publish_at(&rig, &pool, later(2)).await.unwrap();
    ensure!(healed.outcome == Outcome::RecalHealed(2), "{healed:?}");
    ensure!(recals(&rig, &pool).await?.len() == 1);
    ensure!(fr::month_row(&pool).await? == month(dec!(1700), dec!(5)));
    Ok(())
}

/// The recalibration apply's `COMMIT` answer lost: the connection is
/// retired, the confirmation read cannot conclude (the answers are still
/// lost), so the tick refuses without suspending. Once answers flow, the
/// receipt confirms the landed apply as carried.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_lost_recal_apply_ack_is_retired_and_confirmed(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = reset_published(&pool).await?;
    revise(&rig, &pool, 2, dec!(1700), dec!(5)).await?;
    recal_alone(&rig, &pool).await.unwrap();
    for sql in SLOW_COMMIT {
        let sql = sql.replace(
            "AFTER UPDATE ON boundary_snapshots",
            "AFTER INSERT ON projection_checkpoints",
        );
        sqlx::query(&sql).execute(&pool).await?;
    }
    let (proxy, proxied) = fr::through_proxy(&pool).await?;
    let (streams, journal) = registry();
    let (commits, closed) = (proxy.stats().commits, proxy.closed_relays());
    let lose_answers = async {
        while proxy.stats().commits == commits {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        proxy.set_mode(ProxyMode::Blackhole);
    };
    let publication =
        publish(&proxied, &rig.accounting, &streams, &journal, fr::january(), later(2), ASSETS);
    let ((), inconclusive) = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::join!(lose_answers, publication)
    })
    .await?;
    let inconclusive = inconclusive.unwrap_err().to_string();
    ensure!(inconclusive.contains("applying the month's recalibration"), "{inconclusive}");
    ensure!(!streams.is_suspended(JANUARY_STREAM), "an uncertain apply never suspends");
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while proxy.closed_relays() == closed {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the apply's connection is closed, not returned to the pool");
    proxy.set_mode(ProxyMode::Pass);
    ensure!(fr::month_row(&pool).await? == month(dec!(1700), dec!(5)), "COMMIT landed");
    ensure!(receipt_count(&rig, &pool).await? == 1);
    let carried = publish_at(&rig, &pool, later(3)).await.unwrap();
    ensure!(carried.outcome == Outcome::Reflected, "{carried:?}");
    ensure!(rig.version(&pool).await? == 4);
    Ok(())
}

/// A definite apply failure (the projection write refused) suspends the
/// system stream in this process; the projection and its receipt land
/// together or not at all, so neither landed.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_definite_apply_failure_suspends_the_system_stream(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = reset_published(&pool).await?;
    revise(&rig, &pool, 2, dec!(1700), dec!(5)).await?;
    recal_alone(&rig, &pool).await.unwrap();
    for sql in [
        "CREATE FUNCTION refuse_month() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'refused by the fixture'; END $$",
        "CREATE TRIGGER refuse_month BEFORE UPDATE ON monthly_state FOR EACH ROW \
         EXECUTE FUNCTION refuse_month()",
    ] {
        sqlx::query(sql).execute(&pool).await?;
    }
    let settled = everything(&rig, &pool).await?;
    let (streams, journal) = registry();
    let at = later(2);
    let failed = publish(&pool, &rig.accounting, &streams, &journal, fr::january(), at, ASSETS)
        .await
        .unwrap_err()
        .to_string();
    ensure!(failed.contains("refused by the fixture"), "{failed}");
    ensure!(streams.is_suspended(JANUARY_STREAM));
    ensure!(everything(&rig, &pool).await? == settled, "no receipt without its projection");
    ensure!(receipt_count(&rig, &pool).await? == 0);
    let at = later(3);
    let local = refused(
        publish(&pool, &rig.accounting, &streams, &journal, fr::january(), at, ASSETS).await,
    );
    ensure!(matches!(local, Refusal::Suspended(_)), "{local}");
    Ok(())
}

/// A tenant with no activation: 8p-2's zero reset is due in January.
async fn zero_rig(pool: &PgPool) -> Result<(Uuid, BalanceAccounting)> {
    sqlx::query("SELECT create_event_log_partitions(3)").execute(pool).await?;
    let tenant = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO accounting_state (tenant_id,venue_id,budget_model) \
         VALUES ($1,$2,'net_from_start_non_expanding_v1')",
    )
    .bind(tenant)
    .bind(fr::SPOT)
    .execute(pool)
    .await?;
    let accounting = BalanceAccounting::for_daemon(
        robson_exec::venue::AccountKind::BalanceAccount,
        tenant,
        &robson_exec::venue::VenueId::new(fr::SPOT),
        &crate::balance_accounting::GenerationCell::default(),
    )
    .expect("a balance account");
    Ok((tenant, accounting))
}

async fn zero_everything(pool: &PgPool, tenant: Uuid) -> Result<String> {
    let events: i64 = sqlx::query_scalar("SELECT count(*) FROM event_log WHERE tenant_id = $1")
        .bind(tenant)
        .fetch_one(pool)
        .await?;
    let version: i64 =
        sqlx::query_scalar("SELECT version FROM accounting_state WHERE tenant_id = $1")
            .bind(tenant)
            .fetch_one(pool)
            .await?;
    let suspensions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM stream_suspensions WHERE tenant_id = $1")
            .bind(tenant)
            .fetch_one(pool)
            .await?;
    Ok(format!("e{events} {:?} v{version} s{suspensions}", fr::month_row(pool).await?))
}

/// C-3 §1.7, the first-reset append: a suspension committed by another
/// process (never loaded here) refuses the guard after the step.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_durable_suspension_stops_the_first_reset_append(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = Rig::new(&pool).await?;
    rig.complete(&pool, (0, 0, 0)).await?;
    suspend_durably(&pool, rig.tenant, JANUARY_STREAM).await?;
    let settled = everything(&rig, &pool).await?;
    for at in [fr::now(), later(1)] {
        let refusal = reset_refused(publish_at(&rig, &pool, at).await);
        ensure!(matches!(refusal, first_reset::Refusal::Suspended(_)), "{refusal}");
    }
    ensure!(everything(&rig, &pool).await? == settled);
    Ok(())
}

/// The first-reset heal: the projector's guarded write refuses as
/// `Suspended`, never as another writer's reset.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_suspended_reset_apply_is_not_reported_as_foreign(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = Rig::new(&pool).await?;
    rig.complete(&pool, (0, 0, 0)).await?;
    rig.append_alone(&pool).await.unwrap();
    suspend_durably(&pool, rig.tenant, JANUARY_STREAM).await?;
    let settled = everything(&rig, &pool).await?;
    let (streams, journal) = registry();
    let at = later(1);
    let refusal = reset_refused(
        publish(&pool, &rig.accounting, &streams, &journal, fr::january(), at, ASSETS).await,
    );
    ensure!(matches!(refusal, first_reset::Refusal::Suspended(_)), "{refusal}");
    ensure!(!streams.is_suspended(JANUARY_STREAM), "no second suspension is recorded");
    ensure!(everything(&rig, &pool).await? == settled);
    Ok(())
}

/// The recalibration append.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_durable_suspension_stops_the_recalibration_append(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = reset_published(&pool).await?;
    revise(&rig, &pool, 2, dec!(1700), dec!(5)).await?;
    suspend_durably(&pool, rig.tenant, JANUARY_STREAM).await?;
    let settled = everything(&rig, &pool).await?;
    let refusal = refused(publish_at(&rig, &pool, later(1)).await);
    ensure!(matches!(refusal, Refusal::Suspended(_)), "{refusal}");
    ensure!(everything(&rig, &pool).await? == settled);
    Ok(())
}

/// The recalibration heal, and every later poll after a restart.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_persisted_suspension_blocks_every_publication_after_restart(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = reset_published(&pool).await?;
    revise(&rig, &pool, 2, dec!(1700), dec!(5)).await?;
    recal_alone(&rig, &pool).await.unwrap();
    suspend_durably(&pool, rig.tenant, JANUARY_STREAM).await?;
    let settled = everything(&rig, &pool).await?;
    for at in [later(2), later(3), later(4)] {
        let (streams, journal) = registry();
        let refusal = refused(
            publish(&pool, &rig.accounting, &streams, &journal, fr::january(), at, ASSETS).await,
        );
        ensure!(matches!(refusal, Refusal::Suspended(_)), "{refusal}");
        ensure!(!streams.is_suspended(JANUARY_STREAM), "no second suspension is recorded");
    }
    ensure!(everything(&rig, &pool).await? == settled);
    Ok(())
}

/// 8p-2's zero reset append (now after the accounting step) and its apply
/// (the projector's owned-connection entry).
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_durable_suspension_stops_the_zero_reset_append_and_apply(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let (tenant, accounting) = zero_rig(&pool).await?;
    suspend_durably(&pool, tenant, JANUARY_STREAM).await?;
    let settled = zero_everything(&pool, tenant).await?;
    let (streams, journal) = registry();
    let zero = super::super::super::zero_reset(&pool, &accounting, &streams, &journal, fr::now());
    let refusal = reset_refused(zero.await);
    ensure!(matches!(refusal, first_reset::Refusal::Suspended(_)), "{refusal}");
    ensure!(zero_everything(&pool, tenant).await? == settled);

    // The apply: the event stored (as a lost apply leaves it), then the
    // projector's guarded write.
    let event = robson_domain::Event::MonthBoundaryReset {
        capital_base: Decimal::ZERO,
        carried_positions_risk: Decimal::ZERO,
        month: 1,
        year: 2027,
        timestamp: fr::now(),
    };
    let payload = serde_json::to_value(&event)?;
    let stored = robson_eventlog::Event::new(tenant, JANUARY_STREAM, event.event_type(), payload)
        .with_command_id(fr::command());
    let event_id = robson_eventlog::append_event(&pool, JANUARY_STREAM, None, stored).await?;
    let settled = zero_everything(&pool, tenant).await?;
    let mut connection = pool.acquire().await?;
    let envelope = sqlx::query_as(super::super::super::ENVELOPE)
        .bind(event_id)
        .fetch_one(&mut *connection)
        .await?;
    let written = robson_projector::apply::apply_month_boundary_reset_on(
        &mut connection,
        &envelope,
        &accounting,
    )
    .await?;
    ensure!(written == robson_projector::apply::GuardedWrite::Suspended, "{written:?}");
    drop(connection);
    ensure!(zero_everything(&pool, tenant).await? == settled);
    Ok(())
}

/// Process A appended revision 2; process B healed it and published
/// revision 3. A's late apply of revision 2 writes nothing.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_stale_apply_after_a_newer_publication_writes_nothing(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = reset_published(&pool).await?;
    revise(&rig, &pool, 2, dec!(1700), dec!(5)).await?;
    let a = recal_alone(&rig, &pool).await.unwrap();
    let healed = publish_at(&rig, &pool, later(2)).await.unwrap();
    ensure!(healed.outcome == Outcome::RecalHealed(2), "{healed:?}");
    revise(&rig, &pool, 3, dec!(1650), dec!(7)).await?;
    let newer = publish_at(&rig, &pool, later(3)).await.unwrap();
    ensure!(newer.outcome == Outcome::RecalAppended(3), "{newer:?}");
    let settled = everything(&rig, &pool).await?;
    let target = Target {
        month: fr::january(),
        stream: JANUARY_STREAM,
        event_id: a.event_id,
        revision: 2,
        predecessor: Tuple {
            reset_at: fr::stamp(),
            base: dec!(1805),
            risk: dec!(0),
        },
        current: Tuple {
            reset_at: fr::stamp(),
            base: dec!(1700),
            risk: dec!(5),
        },
    };
    let (streams, journal) = registry();
    let accounting = &rig.accounting;
    let scope = scope();
    let late = apply_recal(&pool, accounting, &streams, &journal, &scope, fr::command(), &target);
    let stale = refused(late.await);
    ensure!(matches!(stale, Refusal::Superseded(Some(3), 2)), "{stale}");
    ensure!(!streams.is_suspended(JANUARY_STREAM));
    ensure!(everything(&rig, &pool).await? == settled);
    ensure!(fr::month_row(&pool).await? == month(dec!(1650), dec!(7)));
    Ok(())
}

/// A reproducible generator (xorshift64*) for the publication histories.
struct Seeded(u64);

impl Seeded {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// C-3 §2's property over a generated history (`seed`): six revisions with
/// falling bases; in each step the revision is installed while one to four
/// processes (their own stream registries and locks) publish, and at random
/// a laggard re-applies the previous recalibration it captured before the
/// step. The month's base never rises (it never takes a value older than the
/// pointer); every refusal is a lost race; at quiescence the month carries
/// exactly the pointer's tuple, every recalibration with its receipt.
async fn converge(pool: &PgPool, seed: u64) -> Result<()> {
    use std::{
        sync::atomic::{AtomicBool, Ordering},
        time::Duration,
    };
    let mut rng = Seeded(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let rig = reset_published(pool).await?;
    let mut basis = dec!(1805);
    // The month's tuple by published revision: the reset's, then each one's.
    let mut tuples = vec![(dec!(1805), dec!(0)), (dec!(1805), dec!(0))];
    let lost_race = |error: &Failure| {
        matches!(
            error.downcast_ref::<Refusal>(),
            Some(Refusal::Stale { .. } | Refusal::Duplicate | Refusal::Superseded(..))
        )
    };
    for n in 2..=7 {
        basis -= Decimal::from(1 + rng.below(60));
        let risk = Decimal::from(rng.below(10));
        let laggard = match rig.pointers(pool).await?.2 {
            Some(pointer) if pointer > 1 && rng.below(2) == 0 => {
                let event_id: Uuid = sqlx::query_scalar(
                    "SELECT event_id FROM event_log WHERE tenant_id = $1 AND command_id = $2",
                )
                .bind(rig.tenant)
                .bind(recal_id(pointer))
                .fetch_one(pool)
                .await?;
                Some((pointer, event_id))
            },
            _ => None,
        };
        let publishers_now = 1 + rng.below(4);
        let delays: Vec<Option<u64>> =
            (0..4).map(|i| (i < publishers_now).then(|| rng.below(25))).collect();
        let (install_after, laggard_after) = (rng.below(20), rng.below(30));
        let stop = AtomicBool::new(false);
        let sampler = async {
            let mut seen = vec![];
            while !stop.load(Ordering::Relaxed) {
                if let Some((base, _, _)) = fr::month_row(pool).await? {
                    seen.push(base);
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            Ok::<_, anyhow::Error>(seen)
        };
        let install = async {
            tokio::time::sleep(Duration::from_millis(install_after)).await;
            revise(&rig, pool, n, basis, risk).await
        };
        let shared = &rig;
        let publisher = |delay: Option<u64>| async move {
            let Some(delay) = delay else {
                return None;
            };
            tokio::time::sleep(Duration::from_millis(delay)).await;
            Some(publish_at(shared, pool, later(i64::from(n))).await)
        };
        let publishers = async {
            let (a, b, c, d) = tokio::join!(
                Box::pin(publisher(delays[0])),
                Box::pin(publisher(delays[1])),
                Box::pin(publisher(delays[2])),
                Box::pin(publisher(delays[3])),
            );
            [a, b, c, d]
        };
        let late = async {
            let Some((pointer, event_id)) = laggard else {
                return Ok::<_, anyhow::Error>(());
            };
            tokio::time::sleep(Duration::from_millis(laggard_after)).await;
            let target = Target {
                month: fr::january(),
                stream: JANUARY_STREAM,
                event_id,
                revision: pointer,
                predecessor: Tuple {
                    reset_at: fr::stamp(),
                    base: tuples[pointer as usize - 1].0,
                    risk: tuples[pointer as usize - 1].1,
                },
                current: Tuple {
                    reset_at: fr::stamp(),
                    base: tuples[pointer as usize].0,
                    risk: tuples[pointer as usize].1,
                },
            };
            let (streams, journal) = registry();
            let scope = scope();
            let applied = apply_recal(
                pool,
                &rig.accounting,
                &streams,
                &journal,
                &scope,
                fr::command(),
                &target,
            );
            if let Err(error) = applied.await {
                ensure!(
                    lost_race(&error)
                        || matches!(error.downcast_ref::<Refusal>(), Some(Refusal::Foreign)),
                    "seed {seed}, revision {n}: the laggard: {error}"
                );
            }
            ensure!(!streams.is_suspended(JANUARY_STREAM), "seed {seed}: a laggard suspended");
            Ok(())
        };
        let work = async {
            let results = tokio::join!(Box::pin(install), Box::pin(publishers), Box::pin(late));
            stop.store(true, Ordering::Relaxed);
            results
        };
        let (seen, (installed, published, laggard)) = tokio::join!(sampler, work);
        installed?;
        laggard?;
        for result in published.into_iter().flatten() {
            if let Err(error) = result {
                ensure!(lost_race(&error), "seed {seed}, revision {n}: {error}");
            }
        }
        let seen = seen?;
        for pair in seen.windows(2) {
            ensure!(pair[1] <= pair[0], "seed {seed}, revision {n}: the base rose {pair:?}");
        }
        let mut quiet = None;
        for at in 0..3 {
            let settled = publish_at(&rig, pool, later(i64::from(n) + 1 + at)).await.unwrap();
            if settled.outcome == Outcome::Reflected {
                quiet = Some(settled);
                break;
            }
        }
        ensure!(quiet.is_some(), "seed {seed}, revision {n}: no quiescence");
        ensure!(fr::month_row(pool).await? == month(basis, risk), "seed {seed}, revision {n}");
        ensure!(rig.pointers(pool).await?.2 == Some(n), "seed {seed}, revision {n}");
        let recalibrations = recals(&rig, pool).await?;
        ensure!(receipt_count(&rig, pool).await? == recalibrations.len() as i64, "seed {seed}");
        tuples.push((basis, risk));
    }
    Ok(())
}

#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn concurrent_publishers_converge_on_the_latest_revision(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    converge(&pool, 1).await
}

#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn concurrent_publishers_converge_seed_2(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    converge(&pool, 2).await
}

#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn concurrent_publishers_converge_seed_3(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    converge(&pool, 3).await
}

#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn concurrent_publishers_converge_seed_4(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    converge(&pool, 4).await
}

/// After a recalibration applied, another writer overwrites the base, or
/// restores the predecessor (r3's counterexample): refused as foreign on
/// every poll and never healed back.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_foreign_overwrite_after_a_recalibration_is_never_healed(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = reset_published(&pool).await?;
    revise(&rig, &pool, 2, dec!(1700), dec!(5)).await?;
    publish_at(&rig, &pool, later(1)).await.unwrap();
    for overwrite in [
        "UPDATE monthly_state SET capital_base = 12000 WHERE (year, month) = (2027, 1)",
        "UPDATE monthly_state SET capital_base = 1805, carried_risk = 0 \
         WHERE (year, month) = (2027, 1)",
    ] {
        sqlx::query(overwrite).execute(&pool).await?;
        let settled = everything(&rig, &pool).await?;
        for at in [later(2), later(3)] {
            let refusal = refused(publish_at(&rig, &pool, at).await);
            ensure!(matches!(refusal, Refusal::Foreign), "{overwrite}: {refusal}");
        }
        ensure!(everything(&rig, &pool).await? == settled);
    }
    Ok(())
}

/// Another writer between the view and the append: the guard's
/// `monthly_state` clause refuses and nothing is appended or bumped.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_foreign_writer_between_view_and_append_appends_nothing(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = reset_published(&pool).await?;
    revise(&rig, &pool, 2, dec!(1700), dec!(5)).await?;
    let Step::AppendRecal { revision, chain, .. } = step_now(&rig, &pool).await? else {
        anyhow::bail!("a recalibration is owed");
    };
    sqlx::query("UPDATE monthly_state SET carried_risk = 3 WHERE (year, month) = (2027, 1)")
        .execute(&pool)
        .await?;
    let settled = everything(&rig, &pool).await?;
    let recal = recal_input(revision, chain, later(1));
    let refusal = refused(append_recal(&pool, &rig.accounting, &scope(), &recal).await);
    ensure!(matches!(refusal, Refusal::Foreign), "{refusal}");
    ensure!(everything(&rig, &pool).await? == settled);
    Ok(())
}

/// Polls after a correction keep the corrected base; the reset's basis is
/// never restored.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn repeated_polls_after_a_correction_never_restore_the_reset_basis(
    pool: PgPool,
) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = reset_published(&pool).await?;
    revise(&rig, &pool, 2, dec!(1700), dec!(5)).await?;
    publish_at(&rig, &pool, later(1)).await.unwrap();
    for at in 2..6 {
        let again = publish_at(&rig, &pool, later(at)).await.unwrap();
        ensure!(again.outcome == Outcome::Reflected);
        ensure!(fr::month_row(&pool).await? == month(dec!(1700), dec!(5)));
    }
    Ok(())
}

/// The pointer past the reset and the month's reset gone (another writer):
/// `NewerPointer`, never a replay of the reset.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn publication_past_a_foreign_reset_is_refused(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = reset_published(&pool).await?;
    revise(&rig, &pool, 2, dec!(1700), dec!(5)).await?;
    publish_at(&rig, &pool, later(1)).await.unwrap();
    sqlx::query("DELETE FROM monthly_state WHERE (year, month) = (2027, 1)")
        .execute(&pool)
        .await?;
    let settled = everything(&rig, &pool).await?;
    let refusal = refused(publish_at(&rig, &pool, later(2)).await);
    ensure!(matches!(refusal, Refusal::NewerPointer(1)), "{refusal}");
    ensure!(everything(&rig, &pool).await? == settled);
    Ok(())
}

/// C-3 §3: measured statements per operation (no generation installed): the
/// recalibration append, its guard refusal, and the guarded apply with its
/// receipt.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn measured_publication_counts(pool: PgPool) -> Result<()> {
    // No generation installed (the rig's tenant): append 12, apply 9 (the reset's
    // ~8 plus the receipt), and a recalibration refused by its guard rolls back
    // after 6.
    let measured = measure(&pool, false).await?;
    ensure!(measured == ((1, 12), (1, 9), (1, 6)), "{measured:?}");
    Ok(())
}

/// The same branches with an order-set generation installed: the accounting
/// step adds its generation CAS to every write.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn measured_publication_counts_with_a_generation(pool: PgPool) -> Result<()> {
    let measured = measure(&pool, true).await?;
    // One more statement on every path: the generation CAS (13 / 10 / 7).
    ensure!(measured == ((1, 13), (1, 10), (1, 7)), "{measured:?}");
    Ok(())
}

type Work = (u64, u64);

/// Measures, under the 8p-O layer, the recalibration append, the guarded
/// apply with its receipt, and a guard refusal's rollback point.
async fn measure(pool: &PgPool, generation: bool) -> Result<(Work, Work, Work)> {
    use tracing::instrument::WithSubscriber;
    use tracing_subscriber::layer::SubscriberExt;

    use crate::operation_observation::{job_work_for_test, layer, JOB_METRICS};
    let observed = || tracing_subscriber::registry().with(layer());
    let _serial = JOB_METRICS.lock().await;
    let mut rig = Rig::new(pool).await?;
    if generation {
        rig.accounting = installed(pool, rig.tenant).await?;
    }
    rig.complete(pool, (0, 0, 0)).await?;
    let first = publish_at(&rig, pool, fr::now()).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    ensure!(first.outcome == Outcome::ResetAppended, "{first:?}");
    revise(&rig, pool, 2, dec!(1700), dec!(5)).await?;
    let delta = |before: Work, after: Work| (after.0 - before.0, after.1 - before.1);

    let append = job_work_for_test(Job::BoundaryRecal);
    let apply = job_work_for_test(Job::BoundaryRecalApply);
    publish_at(&rig, pool, later(1)).with_subscriber(observed()).await.unwrap();
    let appended = delta(append, job_work_for_test(Job::BoundaryRecal));
    let applied = delta(apply, job_work_for_test(Job::BoundaryRecalApply));

    revise(&rig, pool, 3, dec!(1650), dec!(5)).await?;
    let Step::AppendRecal { chain, .. } = step_now(&rig, pool).await? else {
        anyhow::bail!("a recalibration is owed");
    };
    sqlx::query("UPDATE monthly_state SET carried_risk = 3 WHERE (year, month) = (2027, 1)")
        .execute(pool)
        .await?;
    let before = job_work_for_test(Job::BoundaryRecal);
    let recal = recal_input(3, chain, later(2));
    let scope = scope();
    let refusal = append_recal(pool, &rig.accounting, &scope, &recal);
    let _ = refused(refusal.with_subscriber(observed()).await);
    let guard_refused = delta(before, job_work_for_test(Job::BoundaryRecal));
    let measured = (appended, applied, guard_refused);
    eprintln!("C-3 measured (operations, statements), generation={generation}: {measured:?}");
    Ok(measured)
}

/// The rig tenant's accounting with an order-set generation installed at
/// version 0 in a live epoch, published to its cell (8l-4's `install`).
async fn installed(pool: &PgPool, tenant: Uuid) -> Result<BalanceAccounting> {
    use crate::{balance_accounting::GenerationCell, spot_order_set_store::JournalGeneration};
    let cell = GenerationCell::default();
    let accounting = BalanceAccounting::for_daemon(
        robson_exec::venue::AccountKind::BalanceAccount,
        tenant,
        &robson_exec::venue::VenueId::new(fr::SPOT),
        &cell,
    )
    .ok_or_else(|| anyhow::anyhow!("a balance account"))?;
    let start = crate::process_epoch::start_epoch(pool, tenant, "c3-measure")
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let generation = JournalGeneration {
        tenant_id: tenant,
        account_scope: accounting.account_scope.clone(),
        generation_id: Uuid::now_v7(),
        process_epoch: start.epoch.epoch_id,
        source_audit_id: Uuid::now_v7(),
    };
    sqlx::query(
        "INSERT INTO spot_order_set_generation (tenant_id, venue_id, account_scope, \
         generation_id, process_epoch, source_audit_id, accounting_version, \
         position_hints_complete) VALUES ($1, $2, $3, $4, $5, $6, 0, true)",
    )
    .bind(tenant)
    .bind(fr::SPOT)
    .bind(&generation.account_scope)
    .bind(generation.generation_id)
    .bind(generation.process_epoch)
    .bind(generation.source_audit_id)
    .execute(pool)
    .await?;
    cell.publish(generation);
    Ok(accounting)
}

/// Whether `result` is another writer's refusal, from the reset's path or
/// the publication's.
fn foreign<T: std::fmt::Debug>(result: Result<T, Failure>) -> bool {
    let error = result.expect_err("a refusal");
    matches!(error.downcast_ref::<Refusal>(), Some(Refusal::Foreign))
        || matches!(
            error.downcast_ref::<first_reset::Refusal>(),
            Some(first_reset::Refusal::Foreign)
        )
}

const FOREIGN_TUPLES: [&str; 3] = [
    "UPDATE monthly_state SET boundary_reset_at = boundary_reset_at + INTERVAL '1 second' \
     WHERE (year, month) = (2027, 1)",
    "UPDATE monthly_state SET capital_base = capital_base + 1 WHERE (year, month) = (2027, 1)",
    "UPDATE monthly_state SET carried_risk = carried_risk + 1 WHERE (year, month) = (2027, 1)",
];

/// The month as the publication left it, restored after a foreign tuple.
async fn restore(pool: &PgPool, base: Decimal, risk: Decimal) -> Result<()> {
    sqlx::query(
        "UPDATE monthly_state SET boundary_reset_at = $1, capital_base = $2, carried_risk = $3 \
         WHERE (year, month) = (2027, 1)",
    )
    .bind(fr::stamp())
    .bind(base)
    .bind(risk)
    .execute(pool)
    .await?;
    Ok(())
}

/// ZB test 7 at the reset pointer: the month's reset time, base or risk
/// differing from the authored reset is another writer's, refused on every
/// poll (never healed, as r2's rule 5 would), with nothing owed and with a
/// recalibration owed.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_foreign_reset_at_the_reset_pointer_is_refused(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = reset_published(&pool).await?;
    for owed in [false, true] {
        if owed {
            revise(&rig, &pool, 2, dec!(1700), dec!(5)).await?;
        }
        for sql in FOREIGN_TUPLES {
            sqlx::query(sql).execute(&pool).await?;
            let settled = everything(&rig, &pool).await?;
            for at in [later(1), later(2)] {
                ensure!(foreign(publish_at(&rig, &pool, at).await), "{sql}, owed {owed}");
            }
            ensure!(everything(&rig, &pool).await? == settled, "{sql}");
            restore(&pool, dec!(1805), dec!(0)).await?;
        }
    }
    let published = publish_at(&rig, &pool, later(3)).await.unwrap();
    ensure!(published.outcome == Outcome::RecalAppended(2), "restored: {published:?}");
    Ok(())
}

/// ZB test 7 past the reset pointer: after a recalibration applied, any
/// differing time, base or risk is refused, with nothing owed and with a
/// newer revision owed.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_foreign_state_past_the_reset_pointer_is_refused(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = reset_published(&pool).await?;
    revise(&rig, &pool, 2, dec!(1700), dec!(5)).await?;
    publish_at(&rig, &pool, later(1)).await.unwrap();
    for owed in [false, true] {
        if owed {
            revise(&rig, &pool, 3, dec!(1650), dec!(5)).await?;
        }
        for sql in FOREIGN_TUPLES {
            sqlx::query(sql).execute(&pool).await?;
            let settled = everything(&rig, &pool).await?;
            for at in [later(2), later(3)] {
                ensure!(foreign(publish_at(&rig, &pool, at).await), "{sql}, owed {owed}");
            }
            ensure!(everything(&rig, &pool).await? == settled, "{sql}");
            restore(&pool, dec!(1700), dec!(5)).await?;
        }
    }
    let published = publish_at(&rig, &pool, later(4)).await.unwrap();
    ensure!(published.outcome == Outcome::RecalAppended(3), "restored: {published:?}");
    Ok(())
}

/// The stream's latest event is not the pointer's publication (a
/// recalibration under another command id): the chain does not bind, so the
/// view is `Unbound` and nothing moves.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_broken_publication_chain_is_unbound(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = reset_published(&pool).await?;
    revise(&rig, &pool, 2, dec!(1700), dec!(5)).await?;
    publish_at(&rig, &pool, later(1)).await.unwrap();
    let event = robson_domain::Event::CapitalBaseRecalibrated {
        previous_capital_base: dec!(1700),
        new_capital_base: dec!(1600),
        wallet_balance: dec!(1805),
        carried_risk: dec!(5),
        reason: "boundary_revision".to_string(),
        evidence: scope().evidence(3, &"0".repeat(64)),
        month: 1,
        year: 2027,
        timestamp: later(1),
    };
    let payload = serde_json::to_value(&event)?;
    let stored =
        robson_eventlog::Event::new(rig.tenant, JANUARY_STREAM, event.event_type(), payload)
            .with_command_id(Uuid::now_v7());
    robson_eventlog::append_event(&pool, JANUARY_STREAM, None, stored).await?;
    revise(&rig, &pool, 3, dec!(1650), dec!(5)).await?;
    let settled = everything(&rig, &pool).await?;
    for at in [later(2), later(3)] {
        let refusal = refused(publish_at(&rig, &pool, at).await);
        ensure!(matches!(refusal, Refusal::Unbound(_)), "{refusal}");
    }
    ensure!(everything(&rig, &pool).await? == settled);
    Ok(())
}

/// The receipt and the recalibration's projection land together: the
/// receipt insert refused leaves the month unrecalibrated and the version
/// unbumped (a receipt written after the apply's `COMMIT` would leave the
/// projection without it), and the projection refused leaves no receipt.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_receipt_without_its_projection_never_lands(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = reset_published(&pool).await?;
    revise(&rig, &pool, 2, dec!(1700), dec!(5)).await?;
    recal_alone(&rig, &pool).await.unwrap();
    for sql in [
        "CREATE FUNCTION refuse_receipt() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN IF NEW.projection_name LIKE 'boundary_publication:%' THEN \
         RAISE EXCEPTION 'receipt refused by the fixture'; END IF; RETURN NEW; END $$",
        "CREATE TRIGGER refuse_receipt BEFORE INSERT ON projection_checkpoints FOR EACH ROW \
         EXECUTE FUNCTION refuse_receipt()",
    ] {
        sqlx::query(sql).execute(&pool).await?;
    }
    let settled = everything(&rig, &pool).await?;
    let failed = publish_at(&rig, &pool, later(2)).await.unwrap_err().to_string();
    ensure!(failed.contains("receipt refused by the fixture"), "{failed}");
    ensure!(everything(&rig, &pool).await? == settled, "no projection without its receipt");
    ensure!(fr::month_row(&pool).await? == month(dec!(1805), dec!(0)));
    sqlx::query("DROP TRIGGER refuse_receipt ON projection_checkpoints")
        .execute(&pool)
        .await?;
    let healed = publish_at(&rig, &pool, later(3)).await.unwrap();
    ensure!(healed.outcome == Outcome::RecalHealed(2), "{healed:?}");
    ensure!(receipt_count(&rig, &pool).await? == 1);
    Ok(())
}

/// A heal owed (the reset, then a recalibration, each appended alone) never
/// applies while the system stream has an open suspension; once the
/// suspension is cleared, the same poll heals it.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn heal_never_applies_a_suspended_system_stream(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let clear = "UPDATE stream_suspensions SET cleared_at = now() WHERE tenant_id = $1";
    let rig = Rig::new(&pool).await?;
    rig.complete(&pool, (0, 0, 0)).await?;
    rig.append_alone(&pool).await.unwrap();
    suspend_durably(&pool, rig.tenant, JANUARY_STREAM).await?;
    let settled = everything(&rig, &pool).await?;
    let refusal = reset_refused(publish_at(&rig, &pool, later(1)).await);
    ensure!(matches!(refusal, first_reset::Refusal::Suspended(_)), "{refusal}");
    ensure!(everything(&rig, &pool).await? == settled);
    ensure!(fr::month_row(&pool).await?.is_none(), "the reset is not applied");
    sqlx::query(clear).bind(rig.tenant).execute(&pool).await?;
    let healed = publish_at(&rig, &pool, later(2)).await.unwrap();
    ensure!(healed.outcome == Outcome::ResetHealed, "{healed:?}");

    revise(&rig, &pool, 2, dec!(1700), dec!(5)).await?;
    recal_alone(&rig, &pool).await.unwrap();
    suspend_durably(&pool, rig.tenant, JANUARY_STREAM).await?;
    let settled = everything(&rig, &pool).await?;
    let refusal = refused(publish_at(&rig, &pool, later(3)).await);
    ensure!(matches!(refusal, Refusal::Suspended(_)), "{refusal}");
    ensure!(everything(&rig, &pool).await? == settled);
    ensure!(fr::month_row(&pool).await? == month(dec!(1805), dec!(0)));
    sqlx::query(clear).bind(rig.tenant).execute(&pool).await?;
    let healed = publish_at(&rig, &pool, later(4)).await.unwrap();
    ensure!(healed.outcome == Outcome::RecalHealed(2), "{healed:?}");
    ensure!(fr::month_row(&pool).await? == month(dec!(1700), dec!(5)));
    Ok(())
}

/// ZB test 8: the stored reset and recalibration re-applied through the
/// daemon's own applies change nothing (the reset's guarded write finds it
/// landed; the recalibration's guard finds its receipt).
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn replaying_the_boundary_events_changes_nothing(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = reset_published(&pool).await?;
    revise(&rig, &pool, 2, dec!(1700), dec!(5)).await?;
    publish_at(&rig, &pool, later(1)).await.unwrap();
    let settled = everything(&rig, &pool).await?;
    let stored = |event_type: &'static str| {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT event_id FROM event_log WHERE tenant_id = $1 AND event_type = $2",
        )
        .bind(rig.tenant)
        .bind(event_type)
        .fetch_one(&pool)
    };
    let reset_id = stored("month_boundary_reset").await?;
    let recal_id = stored("capital_base_recalibrated").await?;
    for _ in 0..2 {
        let mut connection = pool.acquire().await?;
        let envelope = sqlx::query_as(super::super::super::ENVELOPE)
            .bind(reset_id)
            .fetch_one(&mut *connection)
            .await?;
        let written = robson_projector::apply::apply_first_boundary_reset_on(
            &mut connection,
            &envelope,
            &rig.accounting,
        )
        .await?;
        ensure!(written == robson_projector::apply::GuardedWrite::ResetLanded, "{written:?}");
        drop(connection);
        let target = Target {
            month: fr::january(),
            stream: JANUARY_STREAM,
            event_id: recal_id,
            revision: 2,
            predecessor: Tuple {
                reset_at: fr::stamp(),
                base: dec!(1805),
                risk: dec!(0),
            },
            current: Tuple {
                reset_at: fr::stamp(),
                base: dec!(1700),
                risk: dec!(5),
            },
        };
        let (streams, journal) = registry();
        let scope = scope();
        let replay =
            apply_recal(&pool, &rig.accounting, &streams, &journal, &scope, fr::command(), &target);
        replay.await.map_err(|e| anyhow::anyhow!("{e}"))?;
        ensure!(!streams.is_suspended(JANUARY_STREAM));
        ensure!(everything(&rig, &pool).await? == settled);
    }
    Ok(())
}

/// C-3 §1.7 with no accounting row (8p-2's zero reset before the first
/// cutover writes one): the real suspension writer's insert is held open
/// (a trigger sleeps 150 ms after it, under the reset's 300 ms lock
/// timeout) while the zero reset runs. The reset waits
/// for it on `SUSPENSIONS_SERIALIZED`, then its clause sees the committed
/// suspension: nothing is appended. Without the lock the clause reads before
/// the suspension commits and the reset lands beside it.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_suspension_committing_during_a_zero_reset_without_accounting_rows_stops_it(
    pool: PgPool,
) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    sqlx::query("SELECT create_event_log_partitions(3)").execute(&pool).await?;
    let tenant = Uuid::now_v7();
    let accounting = rowless(tenant);
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM accounting_state WHERE tenant_id = $1")
            .bind(tenant)
            .fetch_one(&pool)
            .await?;
    ensure!(rows == 0, "no accounting row");
    let writer = slow_suspension(&pool, tenant).await?;
    let (streams, journal) = registry();
    let zero = super::super::super::zero_reset(&pool, &accounting, &streams, &journal, fr::now());
    let refusal = reset_refused(zero.await);
    ensure!(matches!(refusal, first_reset::Refusal::Suspended(_)), "{refusal}");
    // The reset waited: when it returned, the writer's suspension was
    // already committed and visible.
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM stream_suspensions WHERE tenant_id = $1 AND cleared_at IS NULL",
    )
    .bind(tenant)
    .fetch_one(&pool)
    .await?;
    ensure!(open == 1, "the reset returned before the suspension committed");
    writer.await?.map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let events: i64 = sqlx::query_scalar("SELECT count(*) FROM event_log WHERE tenant_id = $1")
        .bind(tenant)
        .fetch_one(&pool)
        .await?;
    ensure!(events == 0, "the zero reset appended beside the suspension");
    ensure!(fr::month_row(&pool).await?.is_none());
    Ok(())
}

/// The real suspension writer (the journal backend's `record_suspension`)
/// suspending January's system stream, its insert held open 150 ms by a
/// trigger (under the boundary's 300 ms lock timeout); returned once that
/// insert holds its uncommitted `ROW EXCLUSIVE` lock.
async fn slow_suspension(
    pool: &PgPool,
    tenant: Uuid,
) -> Result<tokio::task::JoinHandle<Result<(), robson_exec::order_journal::CommitFailure>>> {
    use robson_exec::order_journal::{JournalBackend as _, StreamSuspensionRow};
    for sql in [
        "CREATE OR REPLACE FUNCTION slow_suspension() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN PERFORM pg_sleep(0.15); RETURN NULL; END $$",
        "CREATE OR REPLACE TRIGGER slow_suspension AFTER INSERT ON stream_suspensions \
         FOR EACH ROW EXECUTE FUNCTION slow_suspension()",
    ] {
        sqlx::query(sql).execute(pool).await?;
    }
    let backend = crate::order_journal_store::PgJournalBackend::new(pool, tenant);
    let row = StreamSuspensionRow {
        suspension_id: Uuid::now_v7(),
        stream_key: JANUARY_STREAM.to_string(),
        stream_kind: "system",
        failed_seq: None,
        month: Some(fr::january()),
        error: "another process".to_string(),
        epoch_id: None,
        suspended_at: Utc::now(),
    };
    let writer = tokio::spawn(async move { backend.record_suspension(&row).await });
    // The writer's uncommitted insert: another backend of this database
    // holding `ROW EXCLUSIVE` on the table (granted; held to its COMMIT,
    // which the trigger delays). This query never matches itself.
    let inserting = "SELECT count(*) FROM pg_locks l \
                     JOIN pg_class c ON c.oid = l.relation \
                     WHERE l.database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
                     AND c.relname = 'stream_suspensions' AND l.mode = 'RowExclusiveLock' \
                     AND l.granted AND l.pid <> pg_backend_pid()";
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while sqlx::query_scalar::<_, i64>(inserting).fetch_one(pool).await? == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        Ok::<_, sqlx::Error>(())
    })
    .await??;
    Ok(writer)
}

/// A balance account with no accounting row (before the first cutover).
fn rowless(tenant: Uuid) -> BalanceAccounting {
    BalanceAccounting::for_daemon(
        robson_exec::venue::AccountKind::BalanceAccount,
        tenant,
        &robson_exec::venue::VenueId::new(fr::SPOT),
        &crate::balance_accounting::GenerationCell::default(),
    )
    .expect("a balance account")
}

/// The zero reset's apply in the same race: its event stored (as a lost
/// apply leaves it), the real writer's suspension held open, then the
/// projector's owned write waits for it and reports `Suspended`.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_suspension_committing_during_a_zero_reset_apply_without_accounting_rows_stops_it(
    pool: PgPool,
) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    sqlx::query("SELECT create_event_log_partitions(3)").execute(&pool).await?;
    let tenant = Uuid::now_v7();
    let accounting = rowless(tenant);
    let event = robson_domain::Event::MonthBoundaryReset {
        capital_base: Decimal::ZERO,
        carried_positions_risk: Decimal::ZERO,
        month: 1,
        year: 2027,
        timestamp: fr::now(),
    };
    let payload = serde_json::to_value(&event)?;
    let stored = robson_eventlog::Event::new(tenant, JANUARY_STREAM, event.event_type(), payload)
        .with_command_id(fr::command());
    let event_id = robson_eventlog::append_event(&pool, JANUARY_STREAM, None, stored).await?;
    let mut connection = pool.acquire().await?;
    let envelope = sqlx::query_as(super::super::super::ENVELOPE)
        .bind(event_id)
        .fetch_one(&mut *connection)
        .await?;
    let writer = slow_suspension(&pool, tenant).await?;
    let written = robson_projector::apply::apply_month_boundary_reset_on(
        &mut connection,
        &envelope,
        &accounting,
    )
    .await?;
    ensure!(written == robson_projector::apply::GuardedWrite::Suspended, "{written:?}");
    drop(connection);
    // The reset waited: when it returned, the writer's suspension was
    // already committed and visible.
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM stream_suspensions WHERE tenant_id = $1 AND cleared_at IS NULL",
    )
    .bind(tenant)
    .fetch_one(&pool)
    .await?;
    ensure!(open == 1, "the reset returned before the suspension committed");
    writer.await?.map_err(|e| anyhow::anyhow!("{e:?}"))?;
    ensure!(fr::month_row(&pool).await?.is_none(), "the reset is not applied");
    Ok(())
}

/// Whether a publication failed at the accounting step for want of the row.
fn no_accounting_row(error: &Failure) -> bool {
    error
        .downcast_ref::<crate::balance_accounting::AccountingRefusal>()
        .is_some_and(|refusal| {
            matches!(refusal, crate::balance_accounting::AccountingRefusal::NoAccountingRow)
        })
}

/// The tenant's accounting row removed, a state the ledger forbids (its
/// invariant trigger refuses the `DELETE`): built under the replica role,
/// as 8l-8's rig builds its fixtures, to prove the refusal does not rest on
/// that trigger alone.
async fn drop_accounting_row(rig: &Rig, pool: &PgPool) -> Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM accounting_state WHERE tenant_id = $1")
        .bind(rig.tenant)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// The month, the pointers and the tenant's events (no accounting version:
/// the row is gone).
async fn rowless_state(rig: &Rig, pool: &PgPool) -> Result<String> {
    let events: i64 = sqlx::query_scalar("SELECT count(*) FROM event_log WHERE tenant_id = $1")
        .bind(rig.tenant)
        .fetch_one(pool)
        .await?;
    Ok(format!(
        "e{events} {:?} {:?}",
        rig.pointers(pool).await?,
        fr::month_row(pool).await?
    ))
}

/// A certified month whose tenant has no accounting row (the cutover writes
/// it; without it the step serializes nothing): the first reset appends
/// nothing.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_first_reset_without_the_accounting_row_appends_nothing(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = Rig::new(&pool).await?;
    rig.complete(&pool, (0, 0, 0)).await?;
    drop_accounting_row(&rig, &pool).await?;
    let settled = rowless_state(&rig, &pool).await?;
    let error = publish_at(&rig, &pool, fr::now()).await.unwrap_err();
    ensure!(no_accounting_row(&error), "{error}");
    ensure!(rowless_state(&rig, &pool).await? == settled);
    Ok(())
}

/// The recalibration's append, likewise.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_recalibration_without_the_accounting_row_appends_nothing(pool: PgPool) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = reset_published(&pool).await?;
    revise(&rig, &pool, 2, dec!(1700), dec!(5)).await?;
    drop_accounting_row(&rig, &pool).await?;
    let settled = rowless_state(&rig, &pool).await?;
    let error = publish_at(&rig, &pool, later(1)).await.unwrap_err();
    ensure!(no_accounting_row(&error), "{error}");
    ensure!(rowless_state(&rig, &pool).await? == settled);
    Ok(())
}

/// The recalibration's apply (a heal), likewise: nothing applied, no receipt.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_recalibration_apply_without_the_accounting_row_applies_nothing(
    pool: PgPool,
) -> Result<()> {
    let _serial = crate::operation_observation::JOB_METRICS.lock().await;
    let rig = reset_published(&pool).await?;
    revise(&rig, &pool, 2, dec!(1700), dec!(5)).await?;
    recal_alone(&rig, &pool).await.unwrap();
    drop_accounting_row(&rig, &pool).await?;
    let settled = rowless_state(&rig, &pool).await?;
    let failed = publish_at(&rig, &pool, later(2)).await.unwrap_err().to_string();
    ensure!(failed.to_lowercase().contains("accounting"), "{failed}");
    ensure!(rowless_state(&rig, &pool).await? == settled);
    ensure!(receipt_count(&rig, &pool).await? == 0);
    Ok(())
}
