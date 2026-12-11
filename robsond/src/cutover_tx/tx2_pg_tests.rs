//! tx2, resume and abandonment on PostgreSQL 16 (ADR-0056 step 8m-4; 8m
//! PLAN-r4 §6.3 steps 5-8, §6.5, §8): the exact post-tx2 state from empty Spot
//! tables with the real handlers; a resume at each stage (append landed and
//! not applied, applied and not anchored, done) acting once and never twice; a
//! foreign version or a different event under the run's command id abandoning;
//! another writer's bump at a zero basis never standing in for the apply; the
//! apply's receipt landing with its bump or not at all, and a dropped apply
//! COMMIT answer reconciled by the resume without a suspension (8m-4 PLAN-r2
//! split C); a receipt not naming exactly the run, its event, stream, tenant
//! and seq, and anchor or activation rows not exactly the run's, each
//! abandoning with its own reason and nothing written; tx2b only from v₁ + 1; a
//! suspended stream and a completing certificate refusing with nothing written;
//! abandonment leaving the activation pending and a second run writing its own
//! rows; the statement counts; and, in crash-points builds, a kill at each 8m-4
//! crash point then a resume.
use anyhow::{anyhow, ensure, Context as _, Result};
use robson_exec::venue::VenueId;
use robson_testkit::db_proxy::{DbProxy, ProxyMode};
use serde_json::{json, Value};
use sqlx::postgres::PgPoolOptions;

use super::*;
use crate::cutover_report::tests::CLEAN;
// tx1's rig: one tenant whose report passes (cutover_tx_pg_tests.rs).
use crate::cutover_tx::pg_tests::Rig;

const SPOT: &str = VenueId::BINANCE_SPOT;
/// Its gate counter at tx1 (`Rig::input`'s 7).
const GATE: i64 = (1_i64 << 32) | 7;

/// tx1's rig with the daemon parts tx2 runs with; the month stream's
/// sequence starts past the rig's reset (seq 1).
struct Tx2Rig {
    rig: Rig,
    streams: EventStreams,
    journal: OrderJournal,
}

impl Tx2Rig {
    async fn new(pool: PgPool) -> Result<Self> {
        Self::from_report(Rig::new(pool).await?).await
    }

    async fn from_report(rig: Rig) -> Result<Self> {
        sqlx::query(
            "INSERT INTO stream_state (stream_key, tenant_id, last_seq)
             SELECT 'system:month_boundary:' || to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM'), $1, 1",
        )
        .bind(rig.tenant())
        .execute(&rig.pool)
        .await?;
        Ok(Self {
            rig,
            streams: EventStreams::default(),
            journal: OrderJournal::unpersisted(),
        })
    }

    fn ctx(&self) -> Tx2Context<'_> {
        self.on(&self.rig.pool)
    }

    fn on<'a>(&'a self, pool: &'a PgPool) -> Tx2Context<'a> {
        Tx2Context {
            pool,
            accounting: &self.rig.accounting,
            streams: &self.streams,
            journal: &self.journal,
        }
    }

    fn input(&self) -> ResumeInput<'_> {
        ResumeInput {
            epoch: self.rig.epoch,
            symbol: &self.rig.symbol,
            venue: &self.rig.venue,
            runtime: CLEAN,
            gate_generation: GATE,
        }
    }

    /// The operator's approval and tx1: the run, stored.
    async fn run(&self) -> Result<StoredRun> {
        let hash = self.rig.approve().await?;
        let pending = self.rig.tx1(&hash).await?;
        let run = read_pending(&self.rig.pool, self.rig.tenant(), SPOT)
            .await?
            .context("tx1 left a pending run")?;
        ensure!(run.cutover_id == pending.cutover_id && run.v1 == pending.v1);
        Ok(run)
    }

    /// The venue's version, 0 before its row exists (tx1 creates it at 0).
    async fn version(&self) -> Result<i64> {
        Ok(sqlx::query_scalar(
            "SELECT COALESCE((SELECT version FROM accounting_state WHERE tenant_id = $1 AND venue_id = $2), 0)",
        )
        .bind(self.rig.tenant())
        .bind(SPOT)
        .fetch_one(&self.rig.pool)
        .await?)
    }

    /// The event ids under `command`.
    async fn recalibrations(&self, command: Uuid) -> Result<Vec<Uuid>> {
        Ok(
            sqlx::query_scalar("SELECT event_id FROM event_log WHERE command_id = $1 ORDER BY seq")
                .bind(command)
                .fetch_all(&self.rig.pool)
                .await?,
        )
    }

    async fn state(&self, id: Uuid) -> Result<(String, Option<String>)> {
        Ok(
            sqlx::query_as(
                "SELECT state, abandon_reason FROM venue_cutovers WHERE cutover_id = $1",
            )
            .bind(id)
            .fetch_one(&self.rig.pool)
            .await?,
        )
    }

    /// The run's anchors and activation bases.
    async fn rows(&self, id: Uuid) -> Result<(i64, i64)> {
        Ok(sqlx::query_as(
            "SELECT (SELECT count(*) FROM cash_anchors WHERE cutover_id = $1),
                    (SELECT count(*) FROM activation_bases WHERE cutover_id = $1)",
        )
        .bind(id)
        .fetch_one(&self.rig.pool)
        .await?)
    }

    /// The current month's base and carried risk, as text.
    async fn month(&self) -> Result<(String, String)> {
        Ok(sqlx::query_as(
            "SELECT capital_base::TEXT, carried_risk::TEXT FROM monthly_state
             WHERE year = EXTRACT(YEAR FROM (now() AT TIME ZONE 'UTC'))
               AND month = EXTRACT(MONTH FROM (now() AT TIME ZONE 'UTC'))",
        )
        .fetch_one(&self.rig.pool)
        .await?)
    }

    /// Run `id`'s apply receipts on any tenant: name, tenant, stream, seq.
    async fn receipts(&self, id: Uuid) -> Result<Vec<(String, Uuid, String, i64)>> {
        Ok(sqlx::query_as(
            "SELECT projection_name, tenant_id, stream_key, last_seq FROM projection_checkpoints
             WHERE starts_with(projection_name, 'spot-cutover-apply:' || $1::UUID::TEXT)
             ORDER BY projection_name",
        )
        .bind(id)
        .fetch_all(&self.rig.pool)
        .await?)
    }

    /// Wait until no session of the fixture database is inside a
    /// transaction: a refusal retires its connection raw, and the server ends
    /// that transaction (and its row locks) once it reads the closed socket.
    async fn settled(&self) -> Result<()> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = current_database() AND pid <> pg_backend_pid()
                AND state LIKE 'idle in transaction%'",
        )
        .fetch_one(&self.rig.pool)
        .await?
            > 0
        {
            ensure!(std::time::Instant::now() < deadline, "a retired transaction lingers");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        Ok(())
    }

    /// The event's seq on its stream.
    async fn seq(&self, event_id: Uuid) -> Result<i64> {
        Ok(sqlx::query_scalar("SELECT seq FROM event_log WHERE event_id = $1")
            .bind(event_id)
            .fetch_one(&self.rig.pool)
            .await?)
    }

    async fn bump(&self, by: i64) -> Result<()> {
        sqlx::query(
            "UPDATE accounting_state SET version = version + $3 WHERE tenant_id = $1 AND venue_id = $2",
        )
        .bind(self.rig.tenant())
        .bind(SPOT)
        .bind(by)
        .execute(&self.rig.pool)
        .await?;
        Ok(())
    }

    /// A new run taken by the real tx2 steps to `stage`: its exact event
    /// appended (`Apply`, v₁), then applied with its receipt (`Anchor`,
    /// v₁ + 1), then anchored (`Done`, v₁ + 2).
    async fn staged(&self, stage: Stage) -> Result<(StoredRun, Rebuilt, Uuid)> {
        ensure!(stage != Stage::Append, "a staged run has its exact append");
        let run = self.run().await?;
        let rebuilt = rebuild(self.rig.tenant(), &run)?;
        let Appended::New(event_id) =
            tx2a(self.ctx(), &run, &rebuilt, &AtomicBool::new(false)).await?
        else {
            return Err(anyhow!("tx2a appended nothing"));
        };
        if stage != Stage::Apply {
            apply(self.ctx(), &run, &rebuilt, event_id).await?;
        }
        if stage == Stage::Done {
            anchor(self.ctx(), &run).await?;
        }
        let (bumps, _, applied) = stage.deltas();
        ensure!(self.version().await? == run.v1 + bumps, "{stage:?}");
        ensure!(self.receipts(run.cutover_id).await?.len() == usize::from(applied), "{stage:?}");
        Ok((run, rebuilt, event_id))
    }

    /// Run `run`'s receipt of `event_id` altered by `mutation`: another
    /// seq, stream, event, run or tenant; a second receipt of the run beside
    /// it; or deleted. Exactly one row changes.
    async fn mutate_receipt(&self, run: &StoredRun, event_id: Uuid, mutation: &str) -> Result<()> {
        let name = receipt_name(run.cutover_id, event_id);
        let rename =
            "UPDATE projection_checkpoints SET projection_name = $2 WHERE projection_name = $1";
        let query = match mutation {
            "seq" => sqlx::query(
                "UPDATE projection_checkpoints SET last_seq = last_seq + 1 WHERE projection_name = $1",
            )
            .bind(name),
            "stream" => sqlx::query(
                "UPDATE projection_checkpoints SET stream_key = stream_key || ':other'
                 WHERE projection_name = $1",
            )
            .bind(name),
            "event" => sqlx::query(rename)
                .bind(name)
                .bind(receipt_name(run.cutover_id, Uuid::now_v7())),
            "run" => sqlx::query(rename).bind(name).bind(receipt_name(Uuid::now_v7(), event_id)),
            "tenant" => sqlx::query(
                "UPDATE projection_checkpoints SET tenant_id = $2 WHERE projection_name = $1",
            )
            .bind(name)
            .bind(Uuid::now_v7()),
            "extra" => sqlx::query(
                "INSERT INTO projection_checkpoints (projection_name, tenant_id, stream_key, last_seq)
                 SELECT $2, tenant_id, stream_key, last_seq FROM projection_checkpoints
                 WHERE projection_name = $1",
            )
            .bind(name)
            .bind(receipt_name(run.cutover_id, Uuid::now_v7())),
            "missing" => {
                sqlx::query("DELETE FROM projection_checkpoints WHERE projection_name = $1").bind(name)
            },
            _ => return Err(anyhow!("no receipt mutation {mutation}")),
        };
        let changed = query.execute(&self.rig.pool).await?.rows_affected();
        ensure!(changed == 1, "{mutation}: {changed} rows");
        Ok(())
    }

    /// A receipt row written beside the apply, at this tenant.
    async fn plant_receipt(&self, name: &str, stream: &str, seq: i64) -> Result<()> {
        sqlx::query(
            "INSERT INTO projection_checkpoints (projection_name, tenant_id, stream_key, last_seq)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(name)
        .bind(self.rig.tenant())
        .bind(stream)
        .bind(seq)
        .execute(&self.rig.pool)
        .await?;
        Ok(())
    }

    /// Run `id`'s cutover anchor written beside tx2b, at `quote` (as text)
    /// or else the run's quote total.
    async fn plant_anchor(&self, id: Uuid, quote: Option<&str>) -> Result<()> {
        let planted = sqlx::query(
            "INSERT INTO cash_anchors (anchor_id, tenant_id, venue_id, kind, cutover_id, quote)
             SELECT gen_random_uuid(), tenant_id, venue_id, 'cutover', cutover_id,
                 COALESCE($2::NUMERIC, quote_total)
             FROM venue_cutovers WHERE cutover_id = $1",
        )
        .bind(id)
        .bind(quote)
        .execute(&self.rig.pool)
        .await?
        .rows_affected();
        ensure!(planted == 1);
        Ok(())
    }

    /// Run `id`'s pending activation basis written beside tx2b, `months_back`
    /// before the run's month, at `previous` and `quote` (as text, else the
    /// run's quote total), its basis their least as the CHECK requires.
    async fn plant_activation(
        &self,
        id: Uuid,
        months_back: i32,
        previous: &str,
        quote: Option<&str>,
    ) -> Result<()> {
        let planted = sqlx::query(
            "INSERT INTO activation_bases (tenant_id, venue_id, cutover_id, month, previous_basis,
                 quote_total, basis, state, created_at)
             SELECT tenant_id, venue_id, cutover_id, (month - make_interval(months => $2))::DATE,
                 $3::NUMERIC, COALESCE($4::NUMERIC, quote_total),
                 LEAST($3::NUMERIC, COALESCE($4::NUMERIC, quote_total)), 'pending', now()
             FROM venue_cutovers WHERE cutover_id = $1",
        )
        .bind(id)
        .bind(months_back)
        .bind(previous)
        .bind(quote)
        .execute(&self.rig.pool)
        .await?
        .rows_affected();
        ensure!(planted == 1);
        Ok(())
    }

    /// Everything a refusal must leave as it found it: the version, the
    /// month's row, every checkpoint of any projection or tenant, the
    /// tenant's anchors and activation bases (whole rows) and its events.
    async fn durable(&self) -> Result<Durable> {
        let tenant = self.rig.tenant();
        let checkpoints = sqlx::query_as(
            "SELECT projection_name, tenant_id, stream_key, last_seq FROM projection_checkpoints
             ORDER BY projection_name, tenant_id, stream_key",
        )
        .fetch_all(&self.rig.pool)
        .await?;
        let anchors = sqlx::query_scalar(
            "SELECT to_jsonb(a)::TEXT FROM cash_anchors a WHERE tenant_id = $1 ORDER BY anchor_id",
        )
        .bind(tenant)
        .fetch_all(&self.rig.pool)
        .await?;
        let bases = sqlx::query_scalar(
            "SELECT to_jsonb(b)::TEXT FROM activation_bases b WHERE tenant_id = $1 ORDER BY cutover_id",
        )
        .bind(tenant)
        .fetch_all(&self.rig.pool)
        .await?;
        let events = sqlx::query_scalar("SELECT count(*) FROM event_log WHERE tenant_id = $1")
            .bind(tenant)
            .fetch_one(&self.rig.pool)
            .await?;
        Ok(Durable {
            version: self.version().await?,
            month: self.month().await?,
            checkpoints,
            anchors,
            bases,
            events,
        })
    }

    /// `refused` abandoned `run` for exactly `reason` and wrote nothing else:
    /// `before` unchanged, no stream suspended.
    async fn abandoned(
        &self,
        case: &str,
        run: &StoredRun,
        refused: Result<Tx2Done, Tx2Refusal>,
        reason: AbandonReason,
        before: &Durable,
    ) -> Result<()> {
        ensure!(
            matches!(refused, Err(Tx2Refusal::Abandoned(actual)) if actual == reason),
            "{case}: {refused:?}, not {reason}"
        );
        self.settled().await?;
        let state = self.state(run.cutover_id).await?;
        ensure!(state == ("abandoned".into(), Some(reason.as_str().into())), "{case}: {state:?}");
        let after = self.durable().await?;
        ensure!(after == *before, "{case}: {before:#?} became {after:#?}");
        let key = rebuild(self.rig.tenant(), run)?.stream_key;
        ensure!(!self.streams.is_suspended(&key), "{case}");
        Ok(())
    }
}

/// [`Tx2Rig::durable`]'s facts.
#[derive(Debug, PartialEq)]
struct Durable {
    version: i64,
    month: (String, String),
    checkpoints: Vec<(String, Uuid, String, i64)>,
    anchors: Vec<String>,
    bases: Vec<String>,
    events: i64,
}

/// From empty Spot tables (no accounting row before tx1, v₁ = 0), tx2 leaves
/// §6.3 step 8's state with the real handlers: v₁ + 2; one recalibration under
/// the run's command id on the month's stream, the rebuilt one; the month's
/// base at the basis and its carried risk 0; the anchor at the quote total
/// with no `as_of`; the activation basis pending at the run's amounts. A
/// resume then finds exactly that expected generation (G1 at v₁ + 2, G2's
/// base, G4 + 1) and writes nothing. Extends 8l-4b's
/// `recalibration_apply_bumps_once_for_the_cutover`; completion is 8m-5's.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn tx2_from_empty_spot_tables_leaves_the_expected_post_tx2_state(pool: PgPool) -> Result<()> {
    let t = Tx2Rig::new(pool).await?;
    let run = t.run().await?;
    ensure!(run.v1 == 0);
    let done = continue_run(t.ctx(), run.cutover_id).await?;
    let expected = Tx2Done { cutover_id: run.cutover_id, version: 2 };
    ensure!(done == expected, "{done:?}");
    ensure!(t.version().await? == 2);
    let rebuilt = rebuild(t.rig.tenant(), &run)?;
    let (stream, event_type, payload, occurred, seq): (String, String, Value, DateTime<Utc>, i64) =
        sqlx::query_as(
            "SELECT stream_key, event_type, payload, occurred_at, seq FROM event_log WHERE command_id = $1",
        )
        .bind(run.command_id)
        .fetch_one(&t.rig.pool)
        .await?;
    ensure!(stream == rebuilt.stream_key && event_type == "capital_base_recalibrated");
    ensure!(
        payload == rebuilt.payload && occurred == run.created_at && seq == 2,
        "{payload}"
    );
    ensure!(t.recalibrations(run.command_id).await?.len() == 1);
    ensure!(t.month().await? == ("0.00000000".into(), "0.00000000".into()));
    let (kind, quote, as_of): (String, String, Option<DateTime<Utc>>) =
        sqlx::query_as("SELECT kind, quote::TEXT, as_of FROM cash_anchors WHERE cutover_id = $1")
            .bind(run.cutover_id)
            .fetch_one(&t.rig.pool)
            .await?;
    ensure!(kind == "cutover" && quote == "2100.1234567891" && as_of.is_none());
    // Killer of "activation basis ≠ month base": the activation basis is the
    // recalibrated base, at the run's exact amounts.
    let activation: (String, Option<DateTime<Utc>>, bool, String, String, String) = sqlx::query_as(
        "SELECT b.state, b.as_of, b.month = c.month, b.previous_basis::TEXT, b.quote_total::TEXT,
                b.basis::TEXT
         FROM activation_bases b JOIN venue_cutovers c USING (tenant_id, venue_id, cutover_id)
         WHERE b.cutover_id = $1",
    )
    .bind(run.cutover_id)
    .fetch_one(&t.rig.pool)
    .await?;
    ensure!(
        activation
            == ("pending".into(), None, true, "0".into(), "2100.1234567891".into(), "0".into()),
        "{activation:?}"
    );
    let basis_equals_base: bool = sqlx::query_scalar(
        "SELECT b.basis = s.capital_base FROM activation_bases b, monthly_state s
         WHERE b.cutover_id = $1 AND (s.year, s.month) =
             (EXTRACT(YEAR FROM b.month)::SMALLINT, EXTRACT(MONTH FROM b.month)::SMALLINT)",
    )
    .bind(run.cutover_id)
    .fetch_one(&t.rig.pool)
    .await?;
    ensure!(basis_equals_base);
    ensure!(t.state(run.cutover_id).await? == ("pending".into(), None));
    // The resume's revalidation finds the expected post-tx2 state.
    let resumed = resume(t.ctx(), t.input(), Some(run.cutover_id)).await?;
    ensure!(resumed == done);
    ensure!(t.version().await? == 2 && t.rows(run.cutover_id).await? == (1, 1));
    ensure!(t.recalibrations(run.command_id).await?.len() == 1);
    Ok(())
}

async fn proxied_pool(pool: &PgPool) -> Result<(DbProxy, PgPool)> {
    let options = pool.connect_options();
    let upstream = tokio::net::lookup_host((options.get_host(), options.get_port()))
        .await?
        .next()
        .context("local fixture address")?;
    ensure!(upstream.ip().is_loopback());
    let proxy = DbProxy::start(upstream).await?;
    let url = robson_testkit::daemon_process::database_url_through(
        &std::env::var("DATABASE_URL")?,
        proxy.addr(),
        options.get_database().context("fixture database")?,
    )?;
    let client = PgPoolOptions::new()
        .max_connections(1)
        .test_before_acquire(false)
        .connect(&url)
        .await?;
    drop(client.acquire().await?);
    Ok((proxy, client))
}

/// The actual COMMIT reply is lost after tx2a only. Resume must reuse the
/// exact event at v₁, apply it once and write the anchor at v₁ + 2.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn append_lost_ack_reuses_only_its_exact_event(pool: PgPool) -> Result<()> {
    let t = Tx2Rig::new(pool).await?;
    let run = t.run().await?;
    let rebuilt = rebuild(t.rig.tenant(), &run)?;
    let (proxy, proxied) = proxied_pool(&t.rig.pool).await?;
    proxy.set_mode(ProxyMode::DropCommitAckOf("INSERT INTO event_log"));
    let lost = tx2a(t.on(&proxied), &run, &rebuilt, &AtomicBool::new(false)).await;
    ensure!(matches!(lost, Err(Tx2Refusal::Uncertain("tx2a"))), "{lost:?}");
    ensure!(proxy.stats().commit_acks_dropped == 1 && proxy.mode() == ProxyMode::Pass);
    let events = t.recalibrations(run.command_id).await?;
    ensure!(events.len() == 1 && t.version().await? == run.v1);
    ensure!(t.receipts(run.cutover_id).await?.is_empty());
    let again = tx2a(t.ctx(), &run, &rebuilt, &AtomicBool::new(false)).await?;
    ensure!(matches!(again, Appended::Reused(id) if id == events[0]));
    let done = resume(t.ctx(), t.input(), None).await?;
    ensure!(done.version == run.v1 + 2, "{done:?}");
    ensure!(t.recalibrations(run.command_id).await? == events);
    ensure!(t.receipts(run.cutover_id).await?.len() == 1);
    ensure!(t.rows(run.cutover_id).await? == (1, 1));
    Ok(())
}

/// Exercise the final append predicate independently of tx2a's earlier
/// read, as if its stream-row wait made the stored month stale.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_stale_month_refuses_the_last_append_write(pool: PgPool) -> Result<()> {
    let t = Tx2Rig::new(pool).await?;
    let run = t.run().await?;
    let rebuilt = rebuild(t.rig.tenant(), &run)?;
    let old_month = run
        .month
        .checked_sub_months(chrono::Months::new(1))
        .context("fixture prior month")?;
    let mut tx = t.rig.pool.begin().await?;
    let _key = participate(&mut tx).await?;
    let refused = append_event_tx_in_utc_month(
        &mut tx,
        &rebuilt.stream_key,
        rebuilt.event.clone(),
        old_month,
    )
    .await;
    ensure!(matches!(refused, Err(EventLogError::AppendMonthChanged)), "{refused:?}");
    tx.rollback().await?;
    ensure!(t.recalibrations(run.command_id).await?.is_empty());
    ensure!(t.version().await? == run.v1);
    // The rollback must also clear the tentative sequence and idempotency row.
    ensure!(matches!(
        tx2a(t.ctx(), &run, &rebuilt, &AtomicBool::new(false)).await?,
        Appended::New(_)
    ));
    Ok(())
}

/// A reducing cutover's exact append can temporarily differ from the still
/// unchanged monthly row. Resuming must apply that append once.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn resume_applies_an_exact_landed_recalibration_that_lowers_the_basis(
    pool: PgPool,
) -> Result<()> {
    let mut rig = Rig::with_reset(pool, Decimal::from(3000)).await?;
    rig.venue.account.as_mut().map_err(|error| anyhow!("{error}"))?.holdings[0]
        .1
        .free = Decimal::from(2100);
    let t = Tx2Rig::from_report(rig).await?;
    let run = t.run().await?;
    ensure!(run.previous_basis == Decimal::from(3000) && run.basis == Decimal::from(2100));
    let rebuilt = rebuild(t.rig.tenant(), &run)?;
    let Appended::New(event_id) = tx2a(t.ctx(), &run, &rebuilt, &AtomicBool::new(false)).await?
    else {
        return Err(anyhow!("tx2a appended nothing"));
    };
    let report =
        cutover_report::read_database(&t.rig.pool, t.rig.tenant(), SPOT, t.rig.epoch).await?;
    ensure!(report.checks.get("c9c") == Some(&false));
    ensure!(t.version().await? == run.v1);
    let done = resume(t.ctx(), t.input(), Some(run.cutover_id)).await?;
    ensure!(done.version == run.v1 + 2);
    ensure!(t.recalibrations(run.command_id).await? == [event_id]);
    ensure!(t.month().await?.0 == "2100.00000000");
    Ok(())
}

/// Killer of "resume re-applies at v₁ + 1": the apply landed and tx2b did
/// not; the resume runs tx2b only, so the version ends at v₁ + 2, not v₁ + 3.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn resume_never_applies_the_recalibration_twice(pool: PgPool) -> Result<()> {
    let t = Tx2Rig::new(pool).await?;
    let run = t.run().await?;
    let rebuilt = rebuild(t.rig.tenant(), &run)?;
    let Appended::New(event_id) = tx2a(t.ctx(), &run, &rebuilt, &AtomicBool::new(false)).await?
    else {
        return Err(anyhow!("tx2a appended nothing"));
    };
    apply(t.ctx(), &run, &rebuilt, event_id).await?;
    ensure!(t.version().await? == run.v1 + 1);
    let done = resume(t.ctx(), t.input(), Some(run.cutover_id)).await?;
    ensure!(done.version == run.v1 + 2 && t.version().await? == run.v1 + 2);
    ensure!(t.recalibrations(run.command_id).await? == [event_id]);
    ensure!(t.month().await? == ("0.00000000".into(), "0.00000000".into()));
    ensure!(t.rows(run.cutover_id).await? == (1, 1));
    Ok(())
}

/// Killer of "tx2b unconditional": after the apply, another writer's bump
/// moves the version to v₁ + 2 with no anchor; tx2b's conditional bump
/// refuses, rolls back (no anchor, no activation, the version unchanged) and
/// the run is abandoned `version_mismatch`.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn tx2b_bumps_only_from_v1_plus_1(pool: PgPool) -> Result<()> {
    let t = Tx2Rig::new(pool).await?;
    let run = t.run().await?;
    let rebuilt = rebuild(t.rig.tenant(), &run)?;
    let Appended::New(event_id) = tx2a(t.ctx(), &run, &rebuilt, &AtomicBool::new(false)).await?
    else {
        return Err(anyhow!("tx2a appended nothing"));
    };
    apply(t.ctx(), &run, &rebuilt, event_id).await?;
    t.bump(1).await?;
    let refused = anchor(t.ctx(), &run).await;
    ensure!(
        matches!(refused, Err(Tx2Refusal::Abandoned(AbandonReason::VersionMismatch))),
        "{refused:?}"
    );
    ensure!(t.version().await? == run.v1 + 2 && t.rows(run.cutover_id).await? == (0, 0));
    let state = t.state(run.cutover_id).await?;
    ensure!(state == ("abandoned".into(), Some("version_mismatch".into())), "{state:?}");
    Ok(())
}

/// §6.5's last row: a version that no tx2 step explains abandons the resume
/// `version_mismatch` with nothing else written: five bumps past v₁, and, for
/// the next run, one bump with no recalibration.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_foreign_version_abandons_the_resume(pool: PgPool) -> Result<()> {
    let t = Tx2Rig::new(pool).await?;
    for by in [5, 1] {
        let run = t.run().await?;
        t.bump(by).await?;
        let refused = resume(t.ctx(), t.input(), Some(run.cutover_id)).await;
        ensure!(
            matches!(refused, Err(Tx2Refusal::Abandoned(AbandonReason::VersionMismatch))),
            "{by}: {refused:?}"
        );
        ensure!(t.state(run.cutover_id).await?.1.as_deref() == Some("version_mismatch"));
        ensure!(t.recalibrations(run.command_id).await?.is_empty());
        ensure!(t.rows(run.cutover_id).await? == (0, 0));
    }
    Ok(())
}

/// Killer of "v₁ + 1 alone treated as the apply" (CODE r1 P2; 8m-4 PLAN-r2
/// `a_foreign_bump_at_zero_never_substitutes_for_the_apply`): at basis 0 with
/// carried risk 0 the apply leaves G2 as it was, so after the exact append
/// another writer's one bump leaves G1-G7 just as the apply would. It never
/// stands in for it: the resume abandons `version_mismatch`; tx2b called
/// directly refuses without the receipt; and a bump between the append and
/// the apply is refused by the apply's own conditional bump. Each time the
/// run is abandoned with no receipt, anchor or month write, the version where
/// the other writer left it and no stream suspended.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_foreign_bump_at_zero_never_substitutes_for_the_apply(pool: PgPool) -> Result<()> {
    let t = Tx2Rig::new(pool).await?;
    for path in ["resume", "anchor", "apply"] {
        let run = t.run().await?;
        ensure!(run.previous_basis.is_zero() && run.basis.is_zero(), "{run:?}");
        let rebuilt = rebuild(t.rig.tenant(), &run)?;
        let appended = tx2a(t.ctx(), &run, &rebuilt, &AtomicBool::new(false)).await?;
        let Appended::New(event_id) = appended else {
            return Err(anyhow!("{path}: tx2a appended nothing"));
        };
        let month = t.month().await?;
        t.bump(1).await?;
        let refused = match path {
            "resume" => resume(t.ctx(), t.input(), Some(run.cutover_id)).await,
            "anchor" => anchor(t.ctx(), &run).await,
            _ => apply(t.ctx(), &run, &rebuilt, event_id).await.and_then(|()| done(&run)),
        };
        ensure!(
            matches!(refused, Err(Tx2Refusal::Abandoned(AbandonReason::VersionMismatch))),
            "{path}: {refused:?}"
        );
        t.settled().await?;
        let state = t.state(run.cutover_id).await?;
        ensure!(state == ("abandoned".into(), Some("version_mismatch".into())), "{path}");
        ensure!(t.version().await? == run.v1 + 1, "{path}");
        ensure!(t.receipts(run.cutover_id).await?.is_empty(), "{path}");
        ensure!(t.rows(run.cutover_id).await? == (0, 0), "{path}");
        ensure!(t.month().await? == month, "{path}");
        ensure!(t.recalibrations(run.command_id).await? == [event_id], "{path}");
        ensure!(!t.streams.is_suspended(&rebuilt.stream_key), "{path}");
    }
    Ok(())
}

/// 8m-4 PLAN-r2 `a_receipt_must_name_the_exact_run_event_and_sequence`. At
/// v₁ + 1 (the real apply landed) and v₁ + 2 (tx2b too), the run's one
/// receipt no longer names exactly the run, its event, the event's stream,
/// tenant and seq, has a second receipt of the run beside it, or is gone.
/// The resume abandons `check_failed` for a receipt of the run that is not
/// its event's (another seq, stream or event, or two) and `version_mismatch`
/// when the tenant holds no receipt of the run (another run's name, another
/// tenant, deleted); tx2b called directly at v₁ + 1 finds no witness and
/// abandons `version_mismatch`. At v₁ a receipt of the exact event abandons
/// the resume `version_mismatch` and tx2a `check_failed`; the exact append
/// bumped twice by another writer is no v₁ + 2; and a receipt at a
/// conflicting seq is never reused: the apply's insert fails definitely and
/// suspends the stream. Each refusal leaves the version, the month row,
/// every checkpoint, anchor, activation basis and event as it found them.
/// Controls: the same fixture's exact receipt is accepted at both stages.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_receipt_must_name_the_exact_run_event_and_sequence(pool: PgPool) -> Result<()> {
    use AbandonReason::{CheckFailed, VersionMismatch};
    let t = Tx2Rig::new(pool).await?;
    for stage in [Stage::Anchor, Stage::Done] {
        let (run, rebuilt, event_id) = t.staged(stage).await?;
        let receipts = t.receipts(run.cutover_id).await?;
        let name = receipt_name(run.cutover_id, event_id);
        let exact = (name, t.rig.tenant(), rebuilt.stream_key, t.seq(event_id).await?);
        ensure!(receipts == [exact], "{stage:?}: {receipts:?}");
        let done = resume(t.ctx(), t.input(), Some(run.cutover_id)).await?;
        ensure!(
            done.version == run.v1 + 2 && t.rows(run.cutover_id).await? == (1, 1),
            "{stage:?}"
        );
        ensure!(abandon(&t.rig.pool, run.cutover_id, AbandonReason::Operator).await?);
    }

    let mutations = [
        ("seq", CheckFailed),
        ("stream", CheckFailed),
        ("event", CheckFailed),
        ("extra", CheckFailed),
        ("run", VersionMismatch),
        ("tenant", VersionMismatch),
        ("missing", VersionMismatch),
    ];
    for stage in [Stage::Anchor, Stage::Done] {
        for (mutation, classified) in mutations {
            for path in ["resume", "anchor"] {
                // At v₁ + 2 tx2b's own bump refuses before it can inspect the
                // witness. Exercise the receipt guard directly at v₁ + 1.
                if path == "anchor" && stage == Stage::Done {
                    continue;
                }
                let case = format!("{stage:?} {mutation} {path}");
                let (run, _, event_id) = t.staged(stage).await?;
                t.mutate_receipt(&run, event_id, mutation).await?;
                let before = t.durable().await?;
                let (refused, reason) = match path {
                    "resume" => {
                        (resume(t.ctx(), t.input(), Some(run.cutover_id)).await, classified)
                    },
                    _ => (anchor(t.ctx(), &run).await, VersionMismatch),
                };
                t.abandoned(&case, &run, refused, reason, &before).await?;
            }
        }
    }

    // At v₁ no apply of the run has landed, so no receipt can stand for one.
    for path in ["resume", "continue"] {
        let (run, rebuilt, event_id) = t.staged(Stage::Apply).await?;
        let name = receipt_name(run.cutover_id, event_id);
        t.plant_receipt(&name, &rebuilt.stream_key, t.seq(event_id).await?).await?;
        let before = t.durable().await?;
        let (refused, reason) = match path {
            "resume" => (resume(t.ctx(), t.input(), Some(run.cutover_id)).await, VersionMismatch),
            _ => (continue_run(t.ctx(), run.cutover_id).await, CheckFailed),
        };
        t.abandoned(&format!("v1 receipt {path}"), &run, refused, reason, &before)
            .await?;
    }
    // Two foreign bumps over the exact append: v₁ + 2 without the receipt.
    let (run, _, _) = t.staged(Stage::Apply).await?;
    t.bump(2).await?;
    let before = t.durable().await?;
    let refused = resume(t.ctx(), t.input(), Some(run.cutover_id)).await;
    t.abandoned("v1 + 2 foreign", &run, refused, VersionMismatch, &before).await?;

    // A receipt already at the run's key with another seq: the apply's
    // insert-only receipt fails the whole apply; nothing is reused.
    let (run, rebuilt, event_id) = t.staged(Stage::Apply).await?;
    let name = receipt_name(run.cutover_id, event_id);
    t.plant_receipt(&name, &rebuilt.stream_key, t.seq(event_id).await? + 1).await?;
    let before = t.durable().await?;
    let failed = apply(t.ctx(), &run, &rebuilt, event_id).await;
    ensure!(matches!(failed, Err(Tx2Refusal::ApplyFailed(_))), "{failed:?}");
    t.settled().await?;
    ensure!(t.durable().await? == before);
    ensure!(t.streams.is_suspended(&rebuilt.stream_key));
    ensure!(t.state(run.cutover_id).await? == ("pending".into(), None));
    Ok(())
}

/// 8m-4 PLAN-r2 `anchor_mutations_refuse_the_wrong_rows`. A first run ends
/// at v₁ + 2 with exactly its rows (the control) and is abandoned, so every
/// later run shares the venue with correct rows of another run at the same
/// amounts. Then, at v₁ + 1 after the real apply, the run's rows are
/// written beside tx2b: an anchor at another quote or the same quote
/// rescaled; an activation basis at another quote total, a rescaled previous
/// basis and basis, or the previous month. tx2b called directly and the
/// resume's tx2b each abandon `check_failed`, their own inserts rolled back.
/// The account's uid no longer the run's abandons the resume
/// `report_changed`; the run's receipt deleted abandons tx2b
/// `version_mismatch`; the month base moved off the basis abandons it
/// `generation_changed`. Each leaves the version at v₁ + 1, every
/// checkpoint, anchor, activation basis and event as it found them.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn anchor_mutations_refuse_the_wrong_rows(pool: PgPool) -> Result<()> {
    use AbandonReason::CheckFailed;
    let t = Tx2Rig::new(pool).await?;
    let (first, _, _) = t.staged(Stage::Done).await?;
    ensure!(t.rows(first.cutover_id).await? == (1, 1));
    ensure!(abandon(&t.rig.pool, first.cutover_id, AbandonReason::Operator).await?);

    type Activation<'a> = Option<(i32, &'a str, Option<&'a str>)>;
    let planted: [(&str, Option<&str>, Activation<'_>); 5] = [
        ("anchor quote", Some("2100"), None),
        ("anchor rescaled quote", Some("2100.12345678910"), None),
        ("activation quote", None, Some((0, "0", Some("2100")))),
        ("activation rescaled basis", None, Some((0, "0.0", None))),
        ("activation month", None, Some((1, "0", None))),
    ];
    for (mutation, anchor_quote, activation) in planted {
        for path in ["anchor", "resume"] {
            let case = format!("{mutation} {path}");
            let (run, _, _) = t.staged(Stage::Anchor).await?;
            t.plant_anchor(run.cutover_id, anchor_quote).await?;
            if let Some((months_back, previous, quote)) = activation {
                t.plant_activation(run.cutover_id, months_back, previous, quote).await?;
            }
            let before = t.durable().await?;
            let refused = match path {
                "anchor" => anchor(t.ctx(), &run).await,
                _ => resume(t.ctx(), t.input(), Some(run.cutover_id)).await,
            };
            t.abandoned(&case, &run, refused, CheckFailed, &before).await?;
            let rows = t.rows(run.cutover_id).await?;
            ensure!(rows == (1, i64::from(activation.is_some())), "{case}: {rows:?}");
        }
    }

    let mut venue = crate::cutover_report::tests::green().1;
    venue.account.as_mut().map_err(|error| anyhow!("{error}"))?.uid = "7654321".into();
    let (run, _, _) = t.staged(Stage::Anchor).await?;
    let before = t.durable().await?;
    let input = ResumeInput { venue: &venue, ..t.input() };
    let refused = resume(t.ctx(), input, Some(run.cutover_id)).await;
    t.abandoned("uid", &run, refused, AbandonReason::ReportChanged, &before).await?;

    let (run, _, event_id) = t.staged(Stage::Anchor).await?;
    t.mutate_receipt(&run, event_id, "missing").await?;
    let before = t.durable().await?;
    let refused = anchor(t.ctx(), &run).await;
    t.abandoned("receipt", &run, refused, AbandonReason::VersionMismatch, &before)
        .await?;

    // Last: the month's base stays off the basis for any later run's tx1.
    let (run, _, _) = t.staged(Stage::Anchor).await?;
    let moved = sqlx::query(
        "UPDATE monthly_state SET capital_base = 1
         WHERE (year, month) = (EXTRACT(YEAR FROM $1::DATE)::SMALLINT, EXTRACT(MONTH FROM $1::DATE)::SMALLINT)",
    )
    .bind(run.month)
    .execute(&t.rig.pool)
    .await?
    .rows_affected();
    ensure!(moved == 1);
    let before = t.durable().await?;
    let refused = anchor(t.ctx(), &run).await;
    t.abandoned("basis", &run, refused, AbandonReason::GenerationChanged, &before)
        .await?;
    ensure!(t.version().await? == run.v1 + 1 && t.rows(run.cutover_id).await? == (0, 0));
    Ok(())
}

/// 8m-4 PLAN-r2 `projection_receipt_and_version_are_atomic`, on a reducing
/// basis so the month row shows whether the recalibration landed. A receipt
/// the apply cannot insert (a row planted at its key) fails the whole
/// transaction: neither the bump, the month's write nor a second receipt
/// lands, the run stays pending and the stream is suspended as for any failed
/// apply. With the stray row gone, the apply lands the bump, the month's base
/// and exactly one receipt naming the run and its event at the event's
/// tenant, stream and seq, and no other checkpoint; tx2b then accepts that
/// witness.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn projection_receipt_and_version_are_atomic(pool: PgPool) -> Result<()> {
    let mut rig = Rig::with_reset(pool, Decimal::from(3000)).await?;
    rig.venue.account.as_mut().map_err(|error| anyhow!("{error}"))?.holdings[0]
        .1
        .free = Decimal::from(2100);
    let t = Tx2Rig::from_report(rig).await?;
    let run = t.run().await?;
    ensure!(run.basis == Decimal::from(2100), "{run:?}");
    let rebuilt = rebuild(t.rig.tenant(), &run)?;
    let Appended::New(event_id) = tx2a(t.ctx(), &run, &rebuilt, &AtomicBool::new(false)).await?
    else {
        return Err(anyhow!("tx2a appended nothing"));
    };
    let seq = t.seq(event_id).await?;
    let name = receipt_name(run.cutover_id, event_id);
    let others = "SELECT count(*) FROM projection_checkpoints
        WHERE NOT starts_with(projection_name, 'spot-cutover-apply:')";
    let cursors: i64 = sqlx::query_scalar(others).fetch_one(&t.rig.pool).await?;
    let month = t.month().await?;
    sqlx::query(
        "INSERT INTO projection_checkpoints (projection_name, tenant_id, stream_key, last_seq)
         VALUES ($1, $2, $3, $4)",
    )
    .bind(&name)
    .bind(t.rig.tenant())
    .bind(&rebuilt.stream_key)
    .bind(seq)
    .execute(&t.rig.pool)
    .await?;
    let failed = apply(t.ctx(), &run, &rebuilt, event_id).await;
    ensure!(matches!(failed, Err(Tx2Refusal::ApplyFailed(_))), "{failed:?}");
    t.settled().await?;
    ensure!(t.streams.is_suspended(&rebuilt.stream_key));
    ensure!(t.version().await? == run.v1 && t.month().await? == month);
    ensure!(t.receipts(run.cutover_id).await?.len() == 1);
    ensure!(t.state(run.cutover_id).await? == ("pending".into(), None));

    sqlx::query("DELETE FROM projection_checkpoints WHERE projection_name = $1")
        .bind(&name)
        .execute(&t.rig.pool)
        .await?;
    t.streams.clear(&rebuilt.stream_key);
    apply(t.ctx(), &run, &rebuilt, event_id).await?;
    ensure!(t.version().await? == run.v1 + 1);
    ensure!(t.month().await?.0 == "2100.00000000");
    let receipts = t.receipts(run.cutover_id).await?;
    ensure!(
        receipts == [(name, t.rig.tenant(), rebuilt.stream_key.clone(), seq)],
        "{receipts:?}"
    );
    ensure!(sqlx::query_scalar::<_, i64>(others).fetch_one(&t.rig.pool).await? == cursors);
    let done = anchor(t.ctx(), &run).await?;
    ensure!(done.version == run.v1 + 2 && t.rows(run.cutover_id).await? == (1, 1));
    Ok(())
}

/// 8m-4 PLAN-r2
/// `lost_apply_commit_ack_reconciles_the_receipt_without_resuspending`:
/// the apply's COMMIT reaches the server and its answer is dropped (the
/// proxy's real fault on the transaction that inserted the receipt). The
/// apply is `Uncertain`, never a definite failure: no stream is suspended.
/// The bump and the receipt landed together, and the resume reads them and
/// runs tx2b only: no second apply, one event, one receipt, v₁ + 2.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn lost_apply_commit_ack_reconciles_the_receipt_without_resuspending(
    pool: PgPool,
) -> Result<()> {
    let t = Tx2Rig::new(pool).await?;
    let run = t.run().await?;
    let rebuilt = rebuild(t.rig.tenant(), &run)?;
    let (proxy, proxied) = proxied_pool(&t.rig.pool).await?;
    proxy.set_mode(ProxyMode::DropCommitAckOf("INSERT INTO public.projection_checkpoints"));
    let lost = continue_run(t.on(&proxied), run.cutover_id).await;
    ensure!(matches!(lost, Err(Tx2Refusal::Uncertain("apply"))), "{lost:?}");
    ensure!(proxy.stats().commit_acks_dropped == 1 && proxy.mode() == ProxyMode::Pass);
    ensure!(!t.streams.is_suspended(&rebuilt.stream_key));
    let events = t.recalibrations(run.command_id).await?;
    ensure!(events.len() == 1 && t.version().await? == run.v1 + 1);
    ensure!(t.receipts(run.cutover_id).await?.len() == 1);
    ensure!(t.rows(run.cutover_id).await? == (0, 0));
    ensure!(t.state(run.cutover_id).await? == ("pending".into(), None));

    let done = resume(t.ctx(), t.input(), Some(run.cutover_id)).await?;
    ensure!(done.version == run.v1 + 2 && t.version().await? == run.v1 + 2);
    ensure!(t.recalibrations(run.command_id).await? == events);
    ensure!(t.receipts(run.cutover_id).await?.len() == 1);
    ensure!(t.rows(run.cutover_id).await? == (1, 1));
    ensure!(!t.streams.is_suspended(&rebuilt.stream_key));
    Ok(())
}

/// A deferred constraint rejects the real COMMIT after the receipt INSERT
/// succeeds. The apply is rolled back, the socket is retired without a
/// ROLLBACK round trip, and the normal journal writes the suspension.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn rejected_apply_commit_retires_and_records_suspension(pool: PgPool) -> Result<()> {
    let mut t = Tx2Rig::new(pool).await?;
    let backend = crate::order_journal_store::PgJournalBackend::new(&t.rig.pool, t.rig.tenant())
        .with_balance_account(true)
        .non_trading();
    t.journal = OrderJournal::new(std::sync::Arc::new(backend), &VenueId::new(SPOT));
    let run = t.run().await?;
    let rebuilt = rebuild(t.rig.tenant(), &run)?;
    let Appended::New(event_id) = tx2a(t.ctx(), &run, &rebuilt, &AtomicBool::new(false)).await?
    else {
        return Err(anyhow!("fixture append failed"));
    };
    sqlx::raw_sql(
        "CREATE FUNCTION test_reject_apply() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'fixture rejects apply COMMIT' USING ERRCODE = '23514'; END $$;
         CREATE CONSTRAINT TRIGGER test_reject_apply AFTER INSERT ON public.projection_checkpoints
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION test_reject_apply();",
    )
    .execute(&t.rig.pool)
    .await?;
    let (proxy, proxied) = proxied_pool(&t.rig.pool).await?;
    let closed = proxy.closed_relays();
    proxy.enable_query_trace(24);
    let result = apply(t.on(&proxied), &run, &rebuilt, event_id).await;
    ensure!(
        matches!(result, Err(Tx2Refusal::ApplyFailed(ref message)) if message.contains("fixture rejects apply COMMIT")),
        "{result:?}"
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        while proxy.closed_relays() == closed {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .context("rejected apply left its raw relay open")?;
    let trace = proxy.query_trace();
    ensure!(trace
        .iter()
        .any(|sql| sql.contains("INSERT INTO public.projection_checkpoints")));
    ensure!(trace.iter().any(|sql| sql.trim() == "COMMIT"));
    ensure!(!trace.iter().any(|sql| sql.trim() == "ROLLBACK"));
    ensure!(t.receipts(run.cutover_id).await?.is_empty());
    ensure!(t.version().await? == run.v1);
    ensure!(t.streams.is_suspended(&rebuilt.stream_key));
    // The failure queues its incident as well as its stream suspension.
    t.journal.flush_pending().await;
    ensure!(t.journal.retry_set_depth() == 0);
    let durable: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM public.stream_suspensions
         WHERE tenant_id = $1 AND stream_key = $2 AND failed_seq = $3",
    )
    .bind(t.rig.tenant())
    .bind(&rebuilt.stream_key)
    .bind(t.seq(event_id).await?)
    .fetch_one(&t.rig.pool)
    .await?;
    ensure!(durable == 1);
    ensure!(t.state(run.cutover_id).await? == ("pending".into(), None));
    Ok(())
}

/// A reply stalls after apply has begun. Observe the socket closing with
/// the fault still armed, then inspect the rolled-back state independently.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn stalled_apply_retires_under_bound(pool: PgPool) -> Result<()> {
    let t = Tx2Rig::new(pool).await?;
    let run = t.run().await?;
    let rebuilt = rebuild(t.rig.tenant(), &run)?;
    let Appended::New(event_id) = tx2a(t.ctx(), &run, &rebuilt, &AtomicBool::new(false)).await?
    else {
        return Err(anyhow!("fixture append failed"));
    };
    let (proxy, proxied) = proxied_pool(&t.rig.pool).await?;
    // The test-only trigger keeps the statement active until the server's
    // statement timeout. A row-lock wait would hit the shorter lock timeout
    // and retire the session server-side before the 2 s client deadline.
    sqlx::raw_sql(
        "CREATE FUNCTION test_delay_apply() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN PERFORM pg_sleep(3); RETURN NEW; END $$;
         CREATE TRIGGER test_delay_apply BEFORE UPDATE ON public.accounting_state
         FOR EACH ROW EXECUTE FUNCTION test_delay_apply();",
    )
    .execute(&t.rig.pool)
    .await?;
    let closed = proxy.closed_relays();
    let fault = async {
        let pid = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let pid = sqlx::query_scalar::<_, i32>(
                    "SELECT pid FROM pg_stat_activity WHERE datname = current_database()
                     AND wait_event = 'PgSleep' AND query LIKE '%UPDATE public.accounting_state%'",
                )
                .fetch_optional(&t.rig.pool)
                .await?;
                if let Some(pid) = pid {
                    return Ok::<_, sqlx::Error>(pid);
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .context("raw apply did not reach the guarded write")??;
        proxy.set_mode(ProxyMode::Blackhole);
        Ok::<_, anyhow::Error>(pid)
    };
    let (result, pid) = tokio::join!(apply(t.on(&proxied), &run, &rebuilt, event_id), fault);
    let pid = pid?;
    ensure!(matches!(result, Err(Tx2Refusal::Timeout("apply"))), "{result:?}");
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let gone: bool = sqlx::query_scalar(
                "SELECT NOT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid = $1)",
            )
            .bind(pid)
            .fetch_one(&t.rig.pool)
            .await?;
            if gone && proxy.closed_relays() > closed {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .context("stalled apply still owns the backend")??;
    ensure!(proxy.mode() == ProxyMode::Blackhole);
    ensure!(t.version().await? == run.v1 && t.receipts(run.cutover_id).await?.is_empty());
    ensure!(!t.streams.is_suspended(&rebuilt.stream_key));
    ensure!(t.rows(run.cutover_id).await? == (0, 0));
    Ok(())
}

/// Killer of "foreign event reused": an event under the run's command id on
/// its stream whose payload is not the rebuilt one (another evidence, which
/// the report's checks do not read) abandons the run
/// `check_failed`, by tx2a's guard and by the resume's classification alike;
/// nothing is appended or applied.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_different_event_under_the_command_id_abandons(pool: PgPool) -> Result<()> {
    let t = Tx2Rig::new(pool).await?;
    for resumed in [false, true] {
        let run = t.run().await?;
        let rebuilt = rebuild(t.rig.tenant(), &run)?;
        // Same base (C9c still passes, so the next round's tx1 does too);
        // another evidence.
        let mut foreign = rebuilt.payload.clone();
        foreign["evidence"] = json!("someone else's");
        let seq: i64 = sqlx::query_scalar(
            "UPDATE stream_state SET last_seq = last_seq + 1 WHERE stream_key = $1 RETURNING last_seq",
        )
        .bind(&rebuilt.stream_key)
        .fetch_one(&t.rig.pool)
        .await?;
        sqlx::query(
            "INSERT INTO event_log (tenant_id, stream_key, seq, event_type, payload, occurred_at, ingested_at,
                 idempotency_key, command_id)
             VALUES ($1, $2, $3, 'capital_base_recalibrated', $4, now(), now(), gen_random_uuid()::TEXT, $5)",
        )
        .bind(t.rig.tenant())
        .bind(&rebuilt.stream_key)
        .bind(seq)
        .bind(&foreign)
        .bind(run.command_id)
        .execute(&t.rig.pool)
        .await?;
        let before = (t.version().await?, t.month().await?);
        let refused = if resumed {
            resume(t.ctx(), t.input(), Some(run.cutover_id)).await
        } else {
            continue_run(t.ctx(), run.cutover_id).await
        };
        ensure!(
            matches!(refused, Err(Tx2Refusal::Abandoned(AbandonReason::CheckFailed))),
            "{resumed}: {refused:?}"
        );
        ensure!(t.state(run.cutover_id).await?.1.as_deref() == Some("check_failed"));
        ensure!(t.recalibrations(run.command_id).await?.len() == 1);
        ensure!((t.version().await?, t.month().await?) == before);
        ensure!(t.rows(run.cutover_id).await? == (0, 0));
    }
    Ok(())
}

/// Before any write: a suspended month stream refuses tx2a; while completion
/// holds the certificate key the try-lock refuses with nothing written and
/// nothing suspended; once it is released, tx2 completes.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_suspended_stream_or_a_completing_certificate_writes_nothing(pool: PgPool) -> Result<()> {
    let t = Tx2Rig::new(pool).await?;
    let run = t.run().await?;
    let key = rebuild(t.rig.tenant(), &run)?.stream_key;
    ensure!(t.streams.suspend(t.journal.gate(), &key, None, "a test's suspension").is_some());
    let suspended = continue_run(t.ctx(), run.cutover_id).await;
    ensure!(
        matches!(&suspended, Err(Tx2Refusal::Suspended(k)) if *k == key),
        "{suspended:?}"
    );
    t.streams.clear(&key);
    let mut completion = t.rig.pool.begin().await?;
    sqlx::query(robson_eventlog::certificate::EXCLUSIVE)
        .execute(&mut *completion)
        .await?;
    let completing = continue_run(t.ctx(), run.cutover_id).await;
    ensure!(matches!(completing, Err(Tx2Refusal::CertificateInProgress)), "{completing:?}");
    ensure!(!t.streams.is_suspended(&key));
    ensure!(t.recalibrations(run.command_id).await?.is_empty() && t.version().await? == run.v1);
    completion.rollback().await?;
    let done = continue_run(t.ctx(), run.cutover_id).await?;
    ensure!(done.version == run.v1 + 2);
    Ok(())
}

/// Killer of "abandon certifies" (ZB test 9): the operator's abandonment
/// leaves the anchor without `as_of` and the activation pending, ends the run
/// once and leaves nothing to resume; the next run writes its own anchor,
/// activation basis and recalibration, from its own v₁.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn abandoned_run_leaves_the_activation_pending(pool: PgPool) -> Result<()> {
    let t = Tx2Rig::new(pool).await?;
    let first = t.run().await?;
    continue_run(t.ctx(), first.cutover_id).await?;
    ensure!(abandon(&t.rig.pool, first.cutover_id, AbandonReason::Operator).await?);
    ensure!(!abandon(&t.rig.pool, first.cutover_id, AbandonReason::Operator).await?);
    ensure!(t.state(first.cutover_id).await? == ("abandoned".into(), Some("operator".into())));
    let resumed = resume(t.ctx(), t.input(), None).await;
    ensure!(matches!(resumed, Err(Tx2Refusal::NoPendingRun)), "{resumed:?}");
    let second = t.run().await?;
    ensure!(second.v1 == first.v1 + 2, "{second:?}");
    let done = continue_run(t.ctx(), second.cutover_id).await?;
    ensure!(done.version == second.v1 + 2);
    type Bases = (Uuid, String, Option<DateTime<Utc>>, Option<DateTime<Utc>>);
    let rows: Vec<Bases> = sqlx::query_as(
        "SELECT b.cutover_id, b.state, b.as_of, a.as_of FROM activation_bases b
         JOIN cash_anchors a USING (tenant_id, venue_id, cutover_id) ORDER BY b.created_at",
    )
    .fetch_all(&t.rig.pool)
    .await?;
    ensure!(
        rows == [
            (first.cutover_id, "pending".into(), None, None),
            (second.cutover_id, "pending".into(), None, None)
        ],
        "{rows:?}"
    );
    ensure!(t.recalibrations(second.command_id).await?.len() == 1);
    Ok(())
}

/// §7.2's counts on one connection, no generation installed: the run's read
/// (1); tx2a, BEGIN, the bounds, the try-lock, the guard, the append's four,
/// COMMIT (9); the apply (8m-4 PLAN-r2 split C), BEGIN, bounds, the exact
/// event, key, conditional bump, the recalibration, the receipt, COMMIT (8);
/// tx2b, BEGIN, bounds, key, conditional bump, the inserts, the re-read,
/// COMMIT (7). The resume at v₁ + 2: BEGIN (read only), bounds, the
/// run, the report, the generation, the guard, the stage, the rows, COMMIT
/// (9). Abandonment: BEGIN, bounds, the run, COMMIT (4).
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn tx2_resume_and_abandonment_send_their_planned_statements(pool: PgPool) -> Result<()> {
    use robson_eventlog::certificate::{PARTICIPATE, TRY_PARTICIPATE};
    let t = Tx2Rig::new(pool).await?;
    let run = t.run().await?;
    let options = t.rig.pool.connect_options();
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
    let trace = |proxy: &DbProxy| -> Vec<String> {
        proxy.query_trace().iter().map(|sql| sql.trim().to_owned()).collect()
    };

    proxy.enable_query_trace(64);
    continue_run(t.on(&proxied), run.cutover_id).await?;
    let sent = trace(&proxy);
    ensure!(sent.len() == 25, "{sent:#?}");
    let starts = |at: usize, head: &str| sent[at].starts_with(head);
    ensure!(starts(0, "SELECT cutover_id, month, uid"), "{sent:#?}");
    // tx2a.
    ensure!(
        sent[1] == "BEGIN" && sent[2] == BOUNDS && sent[3] == TRY_PARTICIPATE,
        "{sent:#?}"
    );
    ensure!(starts(4, "SELECT (SELECT state FROM public.venue_cutovers"), "{sent:#?}");
    ensure!(starts(5, "SELECT next_seq(") && starts(6, "INSERT INTO event_idempotency"));
    ensure!(starts(7, "INSERT INTO event_log") && starts(8, "UPDATE stream_state"));
    ensure!(sent[9] == "COMMIT", "{sent:#?}");
    // The apply: one transaction, the receipt its last statement.
    ensure!(sent[10] == "BEGIN" && sent[11] == BOUNDS, "{sent:#?}");
    ensure!(starts(12, "SELECT event_id, tenant_id, stream_key") && sent[13] == PARTICIPATE);
    ensure!(starts(14, "WITH locked AS") && starts(15, "INSERT INTO monthly_state"));
    ensure!(starts(16, "WITH c AS (SELECT cutover_id") && sent[17] == "COMMIT", "{sent:#?}");
    // tx2b.
    ensure!(sent[18] == "BEGIN" && sent[19] == BOUNDS && sent[20] == PARTICIPATE);
    ensure!(starts(21, "WITH locked AS") && starts(22, "WITH fresh AS"), "{sent:#?}");
    ensure!(starts(23, "SELECT EXISTS") && sent[24] == "COMMIT", "{sent:#?}");

    proxy.enable_query_trace(64);
    resume(t.on(&proxied), t.input(), Some(run.cutover_id)).await?;
    let sent = trace(&proxy);
    ensure!(sent.len() == 9, "{sent:#?}");
    ensure!(sent[0] == READ && sent[1] == BOUNDS && sent[8] == "COMMIT", "{sent:#?}");
    ensure!(sent[2].starts_with("SELECT cutover_id, month, uid"), "{sent:#?}");
    ensure!(sent[3].starts_with("-- The cutover report's database part"), "{sent:#?}");
    ensure!(sent[4].starts_with("-- The cutover certificate's generation"), "{sent:#?}");
    ensure!(sent[5].starts_with("SELECT (SELECT state") && sent[6].starts_with("WITH r AS"));
    ensure!(sent[7].starts_with("SELECT EXISTS"), "{sent:#?}");
    ensure!(!sent.iter().any(|sql| sql == PARTICIPATE || sql == TRY_PARTICIPATE));

    proxy.enable_query_trace(64);
    ensure!(abandon(&proxied, run.cutover_id, AbandonReason::Operator).await?);
    let sent = trace(&proxy);
    ensure!(sent.len() == 4, "{sent:#?}");
    ensure!(sent[0] == "BEGIN" && sent[1] == BOUNDS && sent[3] == "COMMIT", "{sent:#?}");
    ensure!(sent[2].starts_with("UPDATE public.venue_cutovers SET state = 'abandoned'"));
    Ok(())
}

// ---- a kill at each 8m-4 crash point, then a resume (crash-points builds)
// ----

#[cfg(feature = "crash-points")]
const CRASH_CHILD: &str = "cutover_tx::tx2::pg_tests::tx2_crash_child";
#[cfg(feature = "crash-points")]
const CRASH_APP: &str = "robson-8m4-crash";

/// A child running the certificate is killed at `CUTOVER_AFTER_TX1`,
/// `CUTOVER_AFTER_TX2_APPEND` and `CUTOVER_AFTER_TX2` in turn; each time the
/// durable state is the point's (pending at v₁ with no event; one event at
/// v₁; the rows at v₁ + 2), a resume ends it at v₁ + 2 with one recalibration
/// under the command id, and the operator abandons it for the next round.
/// After each, no second recalibration exists and the version never passes
/// v₁ + 2. A fourth kill, after completion itself, recovers the one
/// certificate at v₁ + 3 with pre-activation selected and no pending run.
#[cfg(feature = "crash-points")]
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_kill_at_each_crash_point_then_resume_completes_tx2(pool: PgPool) -> Result<()> {
    use std::os::unix::process::ExitStatusExt;
    let t = Tx2Rig::new(pool).await?;
    let options = t.rig.pool.connect_options();
    let upstream = tokio::net::lookup_host((options.get_host(), options.get_port()))
        .await?
        .next()
        .context("host")?;
    let url = robson_testkit::daemon_process::database_url_through(
        &std::env::var("DATABASE_URL")?,
        upstream,
        options.get_database().context("db")?,
    )?;
    for point in [
        robson_exec::crash_points::CUTOVER_AFTER_TX1,
        robson_exec::crash_points::CUTOVER_AFTER_TX2_APPEND,
        robson_exec::crash_points::CUTOVER_AFTER_TX2,
        robson_exec::crash_points::CUTOVER_AFTER_COMPLETE,
    ] {
        let before = t.version().await?;
        let marker = std::env::temp_dir().join(format!("robson-8m4-crash-{}", t.rig.tenant()));
        let status = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                CRASH_CHILD,
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(robson_exec::crash_points::POINT_ENV, point)
            .env(robson_exec::crash_points::MARKER_FILE_ENV, &marker)
            .env(robson_exec::crash_points::WATCHDOG_ENV, "30")
            .env("ROBSON_TEST_CUTOVER_CRASH_URL", &url)
            .env("ROBSON_TEST_CUTOVER_CRASH_IDS", format!("{} {}", t.rig.tenant(), t.rig.epoch))
            .status()?;
        ensure!(status.signal() == Some(9), "{point}: {status:?}");
        ensure!(std::fs::read_to_string(&marker)? == point);
        std::fs::remove_file(&marker)?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM pg_stat_activity WHERE application_name = $1",
        )
        .bind(CRASH_APP)
        .fetch_one(&t.rig.pool)
        .await?
            > 0
        {
            ensure!(std::time::Instant::now() < deadline, "the child's session lingers");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        if point == robson_exec::crash_points::CUTOVER_AFTER_COMPLETE {
            let (id, command, state, basis): (Uuid, Uuid, String, String) = sqlx::query_as(
                "SELECT r.cutover_id, r.command_id, r.state, b.state FROM public.venue_cutovers r
                 JOIN public.activation_bases b USING (tenant_id, venue_id, cutover_id)
                 WHERE r.tenant_id = $1 AND r.venue_id = $2 AND r.state = 'complete'",
            )
            .bind(t.rig.tenant())
            .bind(SPOT)
            .fetch_one(&t.rig.pool)
            .await?;
            ensure!((state.as_str(), basis.as_str()) == ("complete", "certified"));
            ensure!(t.version().await? == before + 3);
            ensure!(t.recalibrations(command).await?.len() == 1);
            ensure!(matches!(
                completion::status(&t.rig.pool, t.rig.tenant(), SPOT, id).await?,
                completion::RunStatus::Complete
            ));
            ensure!(read_pending(&t.rig.pool, t.rig.tenant(), SPOT).await?.is_none());
            let mode = crate::cutover_mode::read(
                &t.rig.pool,
                robson_exec::venue::AccountKind::BalanceAccount,
                t.rig.tenant(),
                SPOT,
                &t.rig.accounting.account_scope,
                t.rig.epoch,
            )
            .await?
            .context("complete run binds pre-activation")?;
            ensure!(mode.gate_reason() == robson_exec::gate::ReadOnlyReason::PreActivation);
            continue;
        }
        let run = read_pending(&t.rig.pool, t.rig.tenant(), SPOT)
            .await?
            .context("the child's run is pending")?;
        ensure!(run.v1 == before);
        let (version, events, rows) = (
            t.version().await?,
            t.recalibrations(run.command_id).await?.len(),
            t.rows(run.cutover_id).await?,
        );
        let expected = match point {
            "cutover_after_tx1" => (run.v1, 0, (0, 0)),
            "cutover_after_tx2_append" => (run.v1, 1, (0, 0)),
            _ => (run.v1 + 2, 1, (1, 1)),
        };
        ensure!((version, events, rows) == expected, "{point}: {:?}", (version, events, rows));
        let done = resume(t.ctx(), t.input(), Some(run.cutover_id)).await?;
        ensure!(done.version == run.v1 + 2 && t.version().await? == run.v1 + 2, "{point}");
        ensure!(t.recalibrations(run.command_id).await?.len() == 1, "{point}");
        ensure!(t.rows(run.cutover_id).await? == (1, 1), "{point}");
        ensure!(abandon(&t.rig.pool, run.cutover_id, AbandonReason::Operator).await?);
    }
    Ok(())
}

/// The child of the test above: the parent's tenant and epoch, tx1 and tx2
/// on one connection, armed to die at the parent's point.
#[cfg(feature = "crash-points")]
#[test]
#[ignore = "child process of a_kill_at_each_crash_point_then_resume_completes_tx2"]
fn tx2_crash_child() -> Result<()> {
    use std::str::FromStr;

    use sqlx::postgres::PgConnectOptions;

    use crate::{
        balance_accounting::GenerationCell,
        cutover_report::tests::{green, symbol},
    };
    let Ok(url) = std::env::var("ROBSON_TEST_CUTOVER_CRASH_URL") else {
        return Ok(());
    };
    robson_exec::crash_points::arm_from_env();
    let ids = std::env::var("ROBSON_TEST_CUTOVER_CRASH_IDS")?;
    let (tenant, epoch) = ids.split_once(' ').context("two ids")?;
    let (tenant, epoch) = (Uuid::parse_str(tenant)?, Uuid::parse_str(epoch)?);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async move {
            let options = PgConnectOptions::from_str(&url)?.application_name(CRASH_APP);
            let pool = PgPoolOptions::new().max_connections(1).connect_with(options).await?;
            let accounting = BalanceAccounting::for_daemon(
                robson_exec::venue::AccountKind::BalanceAccount,
                tenant,
                &VenueId::new(SPOT),
                &GenerationCell::default(),
            )
            .context("a balance account builds a context")?;
            let t = Tx2Rig {
                rig: Rig {
                    pool,
                    accounting,
                    epoch,
                    symbol: symbol(),
                    venue: green().1,
                },
                streams: EventStreams::default(),
                journal: OrderJournal::unpersisted(),
            };
            if std::env::var(robson_exec::crash_points::POINT_ENV)?
                == robson_exec::crash_points::CUTOVER_AFTER_COMPLETE
            {
                let hash = t.rig.approve().await?;
                let pending = crate::cutover_tx::tx1(&t.rig.pool, crate::cutover_tx::Tx1Input {
                    accounting: &t.rig.accounting,
                    epoch: t.rig.epoch,
                    symbol: &t.rig.symbol,
                    venue: &t.rig.venue,
                    runtime: CLEAN,
                    approved_hash: &hash,
                    gate_generation: t.journal.gate().generation(),
                })
                .await?;
                continue_run(t.ctx(), pending.cutover_id).await?;
                return completion::complete_at_armed_crash_point(t.rig, t.streams, t.journal)
                    .await;
            }
            let run = t.run().await?;
            let done = continue_run(t.ctx(), run.cutover_id).await?;
            anyhow::bail!("the child must die at its crash point: {done:?}")
        })
}

#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn stalled_cutover_reads_retire_their_connection_without_a_write(pool: PgPool) -> Result<()> {
    use robson_testkit::db_proxy::ProxyMode;

    let t = Tx2Rig::new(pool).await?;
    let run = t.run().await?;
    let options = t.rig.pool.connect_options();
    let upstream = tokio::net::lookup_host((options.get_host(), options.get_port()))
        .await?
        .next()
        .context("local fixture address")?;
    ensure!(upstream.ip().is_loopback());
    let proxy = DbProxy::start(upstream).await?;
    let url = robson_testkit::daemon_process::database_url_through(
        &std::env::var("DATABASE_URL")?,
        proxy.addr(),
        options.get_database().context("fixture database")?,
    )?;
    let proxied = PgPoolOptions::new()
        .max_connections(1)
        .test_before_acquire(false)
        .connect(&url)
        .await?;

    for name in ["pending read", "revalidation"] {
        // SQLx pings when it returns a clean connection to the pool. Wait
        // for the idle slot before faulting the application's next read.
        drop(proxied.acquire().await?);
        tokio::time::timeout(Duration::from_secs(2), async {
            while proxied.num_idle() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .with_context(|| format!("{name}: fixture idle checkout"))?;
        let closed = proxy.closed_relays();
        proxy.set_mode(ProxyMode::Blackhole);
        let stalled = async {
            match name {
                "pending read" => continue_run(t.on(&proxied), run.cutover_id).await,
                _ => resume(t.on(&proxied), t.input(), Some(run.cutover_id)).await,
            }
        };
        let result = tokio::time::timeout(Duration::from_secs(4), stalled).await;
        proxy.set_mode(ProxyMode::Pass);
        ensure!(
            matches!(result.with_context(|| format!("{name}: application limit failed"))?, Err(Tx2Refusal::Timeout(actual)) if actual == name)
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while proxy.closed_relays() == closed {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .with_context(|| format!("{name}: detached relay remained open"))?;
        ensure!(t.recalibrations(run.command_id).await?.is_empty());
        ensure!(t.version().await? == run.v1 && t.rows(run.cutover_id).await? == (0, 0));
    }
    Ok(())
}
