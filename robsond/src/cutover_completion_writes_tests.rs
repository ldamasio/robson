//! 8m-5b proofs on PostgreSQL (8m PLAN-r4 §6.4 steps 6a and 6b, §8 row
//! 8m-5): a zero basis certified unchanged; one O2 cut on the anchor, the
//! activation basis and the opening checkpoint, with the hull from O1; a
//! failure after the first statement, or any error, leaves nothing once the
//! caller rolls back; a wrong tenant, venue, scope, run, uid, anchor or month
//! writes nothing, and another tenant's rows never move; an open discrepancy
//! in either direction, or an account already bound at the run's scope,
//! refuses.
use anyhow::{ensure, Result};
use chrono::TimeDelta;
use rust_decimal_macros::dec;
use sqlx::{PgPool, Row};

use super::*;

const VENUE: &str = "binance:spot";
const UID: &str = "4242";
const U_NS: i64 = 150_000_000;

fn utc(text: &str) -> DateTime<Utc> {
    text.parse().expect("RFC 3339 fixture time")
}

/// An observation as stored: cut, send 150 ms later, receipt 350 ms, end
/// 500 ms (u = 150 ms).
fn observed(cut: DateTime<Utc>) -> Observed {
    let ms = TimeDelta::milliseconds;
    Observed {
        cut,
        send_at: cut + ms(150),
        receive_at: cut + ms(350),
        end: cut + ms(500),
    }
}

/// One tenant's pending run on the Spot venue after tx2b: its accounting
/// row, its process epoch and clock sample, the run, its cutover anchor
/// (no `as_of`) and its pending activation basis.
struct Rig {
    tenant: Uuid,
    scope: String,
    run: Uuid,
    anchor: Uuid,
    epoch: Uuid,
    sample: Uuid,
    quote: Decimal,
}

impl Rig {
    async fn new(pool: &PgPool, previous: Decimal, quote: Decimal) -> Result<Self> {
        let (tenant, run, anchor, epoch, sample) =
            (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let scope = format!("cutover-{tenant}");
        sqlx::query("INSERT INTO accounting_state (tenant_id,venue_id,budget_model) VALUES ($1,$2,'net_from_start_non_expanding_v1')")
            .bind(tenant).bind(VENUE).execute(pool).await?;
        sqlx::query("INSERT INTO process_epochs (epoch_id,tenant_id,binary_version) VALUES ($1,$2,'8m-5b-fixture')")
            .bind(epoch).bind(tenant).execute(pool).await?;
        sqlx::query("INSERT INTO clock_samples (sample_id,tenant_id,venue_id,process_epoch,clock_domain,send_wall_seconds,send_wall_nanoseconds,send_tick_before,send_tick_after,receive_wall_seconds,receive_wall_nanoseconds,receive_tick_before,receive_tick_after,server_ms,theta2_ns,r_low_ns,r_high_ns,u2_ns,numeric_verdict,numeric_failures,algorithm_version,recorded_at) VALUES ($1,$2,$4,$3,ROW('boottime',$5::uuid,0,0)::budget_clock_domain_v38,1794614400,0,0,0,1794614400,0,0,0,0,-3589228800000000000,0,0,3589228800200000000,'invalid',1,1,now())")
            .bind(sample).bind(tenant).bind(epoch).bind(VENUE).bind(Uuid::now_v7())
            .execute(pool).await?;
        sqlx::query("INSERT INTO venue_cutovers (cutover_id,tenant_id,venue_id,account_scope,state,month,uid,report,report_hash,generation,generation_hash,v1,budget_model,previous_basis,quote_total,basis,command_id,epoch_id,created_at) VALUES ($1,$2,$3,$4,'pending',DATE '2026-12-01',$5,'{}',repeat('0',64),'{\"schema_version\": 1}',repeat('0',64),0,'net_from_start_non_expanding_v1',$6,$7,LEAST($6,$7),gen_random_uuid(),$8,TIMESTAMPTZ '2026-12-10T11:00:00Z')")
            .bind(run).bind(tenant).bind(VENUE).bind(&scope).bind(UID).bind(previous).bind(quote).bind(epoch)
            .execute(pool).await?;
        sqlx::query("INSERT INTO cash_anchors (anchor_id,tenant_id,venue_id,kind,cutover_id,quote) VALUES ($1,$2,$3,'cutover',$4,$5)")
            .bind(anchor).bind(tenant).bind(VENUE).bind(run).bind(quote).execute(pool).await?;
        sqlx::query("INSERT INTO activation_bases (tenant_id,venue_id,cutover_id,month,previous_basis,quote_total,basis,state,created_at) SELECT tenant_id,venue_id,cutover_id,month,previous_basis,quote_total,basis,'pending',created_at FROM venue_cutovers WHERE cutover_id = $1")
            .bind(run).execute(pool).await?;
        Ok(Self {
            tenant,
            scope,
            run,
            anchor,
            epoch,
            sample,
            quote,
        })
    }

    fn scope(&self) -> Scope<'_> {
        Scope {
            tenant_id: self.tenant,
            venue_id: VENUE,
            account_scope: &self.scope,
            cutover_id: self.run,
            uid: UID,
            anchor_id: self.anchor,
        }
    }

    /// O1 at 12:00:00Z and O2 6 s later, both on this rig's sample.
    fn stamp(&self, o1_cut: &str) -> Stamp {
        let o1 = observed(utc(o1_cut));
        let o2 = observed(o1.cut + TimeDelta::seconds(6));
        let audited = |o: &Observed| audit(o, U_NS, self.sample, self.epoch, self.quote);
        Stamp {
            observed: o2,
            u_ns: U_NS,
            sample_id: self.sample,
            epoch_id: self.epoch,
            depends_start: o1.cut,
            audit: json!({ "o1": audited(&o1), "o2": audited(&o2) }),
        }
    }

    /// A scan checkpoint of this tenant at `cut`.
    async fn checkpoint(&self, pool: &PgPool, cut: &str) -> Result<()> {
        sqlx::query("INSERT INTO cash_checkpoints (tenant_id,venue_id,cut,send_at,receive_at,u_ns,sample_id,epoch_id,interval_start,interval_end,source) VALUES ($1,$2,$3,$3+interval '150 ms',$3+interval '350 ms',150000000,$4,$5,$3,$3+interval '500 ms','scan')")
            .bind(self.tenant).bind(VENUE).bind(utc(cut)).bind(self.sample).bind(self.epoch)
            .execute(pool).await?;
        Ok(())
    }

    /// An open discrepancy of this tenant, `missing` or `extra`.
    async fn discrepancy(&self, pool: &PgPool, direction: &str, delta: Decimal) -> Result<()> {
        sqlx::query("INSERT INTO cash_discrepancies (discrepancy_id,tenant_id,venue_id,direction,state,first_send_at,first_receive_at,first_u_ns,first_sample_id,first_epoch_id,first_interval_start,first_interval_end,first_delta,checkpoint_cut,checkpoint_interval_start,checkpoint_interval_end,opened_version,last_seen_at,min_delta) VALUES ($1,$2,$3,$4,'open',$5+interval '150 ms',$5+interval '350 ms',150000000,$6,$7,$5,$5+interval '500 ms',$8,$5,$5,$5+interval '500 ms',0,$5+interval '350 ms',$8)")
            .bind(Uuid::now_v7()).bind(self.tenant).bind(VENUE).bind(direction)
            .bind(utc("2026-12-10T09:00:00Z")).bind(self.sample).bind(self.epoch).bind(delta)
            .execute(pool).await?;
        Ok(())
    }
}

/// The caller's side: one transaction, committed only on `Ok`.
async fn attempt(
    pool: &PgPool,
    scope: &Scope<'_>,
    stamp: &Stamp,
) -> Result<Result<(), CompletionWriteError>> {
    let mut tx = pool.begin().await?;
    let key = robson_eventlog::certificate::exclude(&mut tx).await?;
    let done = write(&mut tx, key.participating(), scope, stamp).await;
    match done {
        Ok(()) => tx.commit().await?,
        Err(_) => tx.rollback().await?,
    }
    Ok(done)
}

/// Every row completion may touch, and every accounting version.
async fn snapshot(pool: &PgPool) -> Result<String> {
    Ok(sqlx::query_scalar(
        "SELECT concat_ws(' | ',
            (SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.cutover_id), '[]')::text FROM venue_cutovers t),
            (SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.anchor_id), '[]')::text FROM cash_anchors t),
            (SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.cutover_id), '[]')::text FROM activation_bases t),
            (SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.venue_id, t.account_scope), '[]')::text FROM venue_accounts t),
            (SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.tenant_id, t.venue_id), '[]')::text FROM cash_checkpoints t),
            (SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.tenant_id, t.venue_id), '[]')::text FROM accounting_state t))",
    )
    .fetch_one(pool)
    .await?)
}

fn counts(done: &Result<(), CompletionWriteError>) -> Option<(i64, i64, i64, i64, u64)> {
    let Err(CompletionWriteError::Counts {
        run,
        anchor,
        activation,
        account,
        checkpoint,
    }) = done
    else {
        return None;
    };
    Some((*run, *anchor, *activation, *account, *checkpoint))
}

/// Killer of "checkpoint cut ≠ `as_of`" and of a basis rewritten at
/// certification: at basis 0 (previous 0, a 10-decimal quote) the anchor,
/// the activation basis and the checkpoint carry O2's cut and observation,
/// the hull is [O1's cut, O2's end], the basis stays 0, the run is complete
/// with both observations audited, the account is bound to the run, and no
/// version moves. A second completion of the same run writes nothing.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn anchor_activation_and_checkpoint_share_the_o2_cut(pool: PgPool) -> Result<()> {
    let rig = Rig::new(&pool, dec!(0), dec!(1805.1234567891)).await?;
    let stamp = rig.stamp("2026-12-10T12:00:00Z");
    let o2 = stamp.observed;
    attempt(&pool, &rig.scope(), &stamp).await??;
    let row = sqlx::query(
        "SELECT r.state AS run_state, r.observations #>> '{o2,quote_total}' AS audited,
                r.observations #>> '{o1,sample_id}' AS o1_sample,
                a.as_of AS anchor_as_of, a.send_at, a.receive_at, a.u_ns, a.sample_id, a.epoch_id,
                a.interval_start, a.interval_end, a.depends_start, a.depends_end,
                b.state AS basis_state, b.as_of AS basis_as_of, b.basis::text AS basis,
                b.previous_basis::text AS previous, b.quote_total::text AS quote,
                k.cut, k.send_at AS k_send, k.receive_at AS k_receive, k.u_ns AS k_u, k.sample_id AS k_sample,
                k.epoch_id AS k_epoch, k.interval_start AS k_start, k.interval_end AS k_end, k.source,
                k.anchor_id AS k_anchor, va.uid, va.account_scope, va.cutover_id AS bound_run,
                s.version
         FROM venue_cutovers r
         JOIN cash_anchors a ON a.cutover_id = r.cutover_id
         JOIN activation_bases b ON b.cutover_id = r.cutover_id
         JOIN cash_checkpoints k ON (k.tenant_id, k.venue_id) = (r.tenant_id, r.venue_id)
         JOIN venue_accounts va ON va.cutover_id = r.cutover_id
         JOIN accounting_state s ON (s.tenant_id, s.venue_id) = (r.tenant_id, r.venue_id)
         WHERE r.cutover_id = $1",
    )
    .bind(rig.run)
    .fetch_one(&pool)
    .await?;
    let at = |column: &str| row.get::<DateTime<Utc>, _>(column);
    ensure!(row.get::<String, _>("run_state") == "complete");
    ensure!(row.get::<String, _>("audited") == "1805.1234567891");
    ensure!(row.get::<String, _>("o1_sample") == rig.sample.to_string());
    for column in [
        "anchor_as_of",
        "interval_start",
        "basis_as_of",
        "cut",
        "k_start",
    ] {
        ensure!(at(column) == o2.cut, "{column} is not O2's cut");
    }
    for column in ["interval_end", "depends_end", "k_end"] {
        ensure!(at(column) == o2.end, "{column} is not O2's end");
    }
    ensure!(
        at("depends_start") == stamp.depends_start,
        "the hull does not start at O1's cut"
    );
    ensure!(at("send_at") == o2.send_at && at("k_send") == o2.send_at);
    ensure!(at("receive_at") == o2.receive_at && at("k_receive") == o2.receive_at);
    ensure!(row.get::<i64, _>("u_ns") == U_NS && row.get::<i64, _>("k_u") == U_NS);
    ensure!(
        row.get::<Uuid, _>("sample_id") == rig.sample
            && row.get::<Uuid, _>("k_sample") == rig.sample
    );
    ensure!(
        row.get::<Uuid, _>("epoch_id") == rig.epoch && row.get::<Uuid, _>("k_epoch") == rig.epoch
    );
    ensure!(row.get::<String, _>("basis_state") == "certified");
    ensure!(row.get::<String, _>("basis") == "0" && row.get::<String, _>("previous") == "0");
    ensure!(row.get::<String, _>("quote") == "1805.1234567891");
    ensure!(
        row.get::<String, _>("source") == "cutover" && row.get::<Uuid, _>("k_anchor") == rig.anchor
    );
    ensure!(
        row.get::<String, _>("uid") == UID && row.get::<String, _>("account_scope") == rig.scope
    );
    ensure!(row.get::<Uuid, _>("bound_run") == rig.run);
    ensure!(row.get::<i64, _>("version") == 0, "completion's writes bump nothing");
    let before = snapshot(&pool).await?;
    let again = attempt(&pool, &rig.scope(), &stamp).await?;
    ensure!(counts(&again) == Some((0, 0, 0, 0, 0)), "{again:?}");
    ensure!(snapshot(&pool).await? == before);
    Ok(())
}

/// Killer of a partial completion: the first statement lands and the
/// checkpoint affects no row (a test-only trigger), or the first
/// statement fails outright (a sample of no clock record); after the
/// caller's rollback every row is as before and the run stays pending.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_failed_completion_leaves_nothing_written(pool: PgPool) -> Result<()> {
    let rig = Rig::new(&pool, dec!(0), dec!(1805)).await?;
    rig.checkpoint(&pool, "2026-12-09T00:00:00Z").await?;
    sqlx::raw_sql(
        "CREATE FUNCTION test_skip_cutover_checkpoint() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN IF NEW.source = 'cutover' THEN RETURN NULL; END IF; RETURN NEW; END $$;
         CREATE TRIGGER test_skip_cutover_checkpoint BEFORE INSERT OR UPDATE ON cash_checkpoints
         FOR EACH ROW EXECUTE FUNCTION test_skip_cutover_checkpoint();",
    )
    .execute(&pool)
    .await?;
    let before = snapshot(&pool).await?;
    let late = attempt(&pool, &rig.scope(), &rig.stamp("2026-12-10T12:00:00Z")).await?;
    ensure!(counts(&late) == Some((1, 1, 1, 1, 0)), "{late:?}");
    ensure!(snapshot(&pool).await? == before, "a partial completion survived");
    let mut unknown = rig.stamp("2026-12-10T12:00:00Z");
    unknown.sample_id = Uuid::now_v7();
    let failed = attempt(&pool, &rig.scope(), &unknown).await?;
    ensure!(matches!(failed, Err(CompletionWriteError::Database(_))), "{failed:?}");
    ensure!(snapshot(&pool).await? == before);
    let state: String =
        sqlx::query_scalar("SELECT state FROM venue_cutovers WHERE cutover_id = $1")
            .bind(rig.run)
            .fetch_one(&pool)
            .await?;
    ensure!(state == "pending");
    Ok(())
}

/// Killer of a loosened predicate: each wrong tenant, venue, scope, run,
/// uid or anchor, another tenant's run or anchor, and an O2 outside the
/// run's month write nothing; the right scope then completes and the other
/// tenant's run, anchor, basis and checkpoint never move.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_wrong_scope_or_run_writes_nothing(pool: PgPool) -> Result<()> {
    let rig = Rig::new(&pool, dec!(0), dec!(1805)).await?;
    let other = Rig::new(&pool, dec!(0), dec!(1805)).await?;
    other.checkpoint(&pool, "2026-12-01T00:00:00Z").await?;
    let stamp = rig.stamp("2026-12-10T12:00:00Z");
    let before = snapshot(&pool).await?;
    let right = rig.scope();
    let mut wrong = vec![right; 9];
    wrong[0].tenant_id = Uuid::now_v7();
    wrong[1].tenant_id = other.tenant;
    wrong[2].venue_id = "binance:usdm";
    wrong[3].account_scope = "another-scope";
    wrong[4].cutover_id = Uuid::now_v7();
    wrong[5].cutover_id = other.run;
    wrong[6].uid = "4243";
    wrong[7].anchor_id = Uuid::now_v7();
    wrong[8].anchor_id = other.anchor;
    for scope in &wrong {
        let done = attempt(&pool, scope, &stamp).await?;
        ensure!(
            counts(&done).is_some_and(|c| c.4 == 0 && c != (1, 1, 1, 1, 0)),
            "{scope:?}: {done:?}"
        );
        ensure!(snapshot(&pool).await? == before, "{scope:?} wrote");
    }
    let january = attempt(&pool, &right, &rig.stamp("2027-01-01T00:00:01Z")).await?;
    ensure!(counts(&january) == Some((0, 0, 0, 0, 0)), "{january:?}");
    ensure!(snapshot(&pool).await? == before);
    let theirs = "SELECT concat_ws(' | ',
        (SELECT to_jsonb(r)::text FROM venue_cutovers r WHERE cutover_id = $1),
        (SELECT to_jsonb(a)::text FROM cash_anchors a WHERE cutover_id = $1),
        (SELECT to_jsonb(b)::text FROM activation_bases b WHERE cutover_id = $1),
        (SELECT to_jsonb(k)::text FROM cash_checkpoints k WHERE tenant_id = $2))";
    let other_before: String = sqlx::query_scalar(theirs)
        .bind(other.run)
        .bind(other.tenant)
        .fetch_one(&pool)
        .await?;
    attempt(&pool, &right, &stamp).await??;
    let other_after: String = sqlx::query_scalar(theirs)
        .bind(other.run)
        .bind(other.tenant)
        .fetch_one(&pool)
        .await?;
    ensure!(other_after == other_before, "another tenant's rows moved");
    Ok(())
}

/// An open discrepancy in either direction or a binding at this run's
/// scope refuses. A binding at a different scope is left untouched.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn an_open_discrepancy_or_a_bound_scope_refuses(pool: PgPool) -> Result<()> {
    for (direction, delta) in [("missing", dec!(-5)), ("extra", dec!(5))] {
        let rig = Rig::new(&pool, dec!(0), dec!(1805)).await?;
        rig.discrepancy(&pool, direction, delta).await?;
        let before = snapshot(&pool).await?;
        let done = attempt(&pool, &rig.scope(), &rig.stamp("2026-12-10T12:00:00Z")).await?;
        ensure!(counts(&done) == Some((0, 0, 0, 0, 0)), "{direction}: {done:?}");
        ensure!(snapshot(&pool).await? == before);
    }
    let rig = Rig::new(&pool, dec!(0), dec!(1805)).await?;
    let owner = Uuid::now_v7();
    sqlx::query("INSERT INTO accounting_state (tenant_id,venue_id,budget_model) VALUES ($1,$2,'net_from_start_non_expanding_v1')")
        .bind(owner).bind(VENUE).execute(&pool).await?;
    sqlx::query(include_str!("../tests/fixtures/bound_venue_account.sql"))
        .bind(VENUE)
        .bind(&rig.scope)
        .bind(owner)
        .bind(UID)
        .execute(&pool)
        .await?;
    let before = snapshot(&pool).await?;
    let done = attempt(&pool, &rig.scope(), &rig.stamp("2026-12-10T12:00:00Z")).await?;
    ensure!(counts(&done) == Some((0, 0, 0, 0, 0)), "{done:?}");
    ensure!(snapshot(&pool).await? == before);

    let unbound = Rig::new(&pool, dec!(0), dec!(1805)).await?;
    let done = attempt(&pool, &unbound.scope(), &unbound.stamp("2026-12-10T12:00:00Z")).await?;
    ensure!(done.is_ok(), "{done:?}");
    let original: Uuid = sqlx::query_scalar(
        "SELECT tenant_id FROM venue_accounts WHERE venue_id = $1 AND account_scope = $2",
    )
    .bind(VENUE)
    .bind(&rig.scope)
    .fetch_one(&pool)
    .await?;
    ensure!(original == owner);
    Ok(())
}
