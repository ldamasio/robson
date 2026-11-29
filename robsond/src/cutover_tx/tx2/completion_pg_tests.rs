#![cfg(all(test, feature = "postgres"))]
//! 8m-5b's completion on PostgreSQL 16 (8m PLAN-r4 §6.4, §6.7, §8 row
//! 8m-5), on a run tx1 and tx2 left at `Done` with the real code and O1/O2
//! qualified by 8m-5a over receipts of this process's epoch: completion at
//! v₁ + 3 and its exact status read; a stale O2 abandoning before the
//! transaction; a shared participant holding the key when completion asks
//! for it, whose write (an event, or a bump) completion waits for, sees and
//! abandons on; a participant asking while completion holds the key, ordered
//! after its `COMMIT` (and an append's try-lock refused); the key's wait
//! expiring at its 2 s bound; and a real dropped `COMMIT` answer, uncertain,
//! never abandoned, then read complete.
use anyhow::{anyhow, ensure, Context as _, Result};
use chrono::Utc;
use robson_connectors::binance::spot::{
    SpotAccount, SpotAccountBalance, SpotPreparedRead, SpotReadBody,
};
use robson_eventlog::certificate::{PARTICIPATE, TRY_PARTICIPATE};
use robson_exec::{
    clock_records::RawClockCapture,
    order_journal::OrderJournal,
    venue_clock::{ClockDomain, TickCapture},
};
use robson_testkit::db_proxy::{DbProxy, ProxyMode};
use rust_decimal::Decimal;
use sqlx::postgres::PgPoolOptions;
use tokio::time::Instant;

use super::*;
use crate::{
    cutover_observation::{observation, pair},
    cutover_report::tests::CLEAN,
    cutover_tx::{pg_tests::Rig, tx1, tx2::continue_run, Tx1Input},
    event_streams::EventStreams,
    venue_clock_http::TimeError,
    venue_clock_owner::reads::{Read, ReadBody, ReadReceipt},
};

const SPOT: &str = "binance:spot";
const SECOND: i128 = 1_000_000_000;
/// u ≤ 1 s: u = 101 ms.
const U2: i128 = 202_000_001;
const TRIP: i128 = 300_000_007;
/// O1's send tick.
const T1: i128 = 100 * SECOND;

/// tx1's rig, its run through tx1 (gate generation 0, the unpersisted
/// journal's) and tx2 to `Done`, with the daemon parts completion runs with.
struct Ready {
    rig: Rig,
    streams: EventStreams,
    journal: OrderJournal,
    run: StoredRun,
}

impl Ready {
    async fn new(pool: PgPool) -> Result<Self> {
        let rig = Rig::new(pool).await?;
        sqlx::query(
            "INSERT INTO stream_state (stream_key, tenant_id, last_seq)
             SELECT 'system:month_boundary:' || to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM'), $1, 1",
        )
        .bind(rig.tenant())
        .execute(&rig.pool)
        .await?;
        let hash = rig.approve().await?;
        let input = Tx1Input {
            accounting: &rig.accounting,
            epoch: rig.epoch,
            symbol: &rig.symbol,
            venue: &rig.venue,
            runtime: CLEAN,
            approved_hash: &hash,
            gate_generation: 0,
        };
        let pending = tx1(&rig.pool, input).await?;
        let (streams, journal) = (EventStreams::default(), OrderJournal::unpersisted());
        let ctx = Tx2Context {
            pool: &rig.pool,
            accounting: &rig.accounting,
            streams: &streams,
            journal: &journal,
        };
        let tx2 = continue_run(ctx, pending.cutover_id).await?;
        ensure!(tx2.version == pending.v1 + 2, "{tx2:?}");
        let run = read_pending(&rig.pool, rig.tenant(), SPOT).await?.context("pending")?;
        Ok(Self { rig, streams, journal, run })
    }

    fn on<'a>(&'a self, pool: &'a PgPool) -> Tx2Context<'a> {
        Tx2Context {
            pool,
            accounting: &self.rig.accounting,
            streams: &self.streams,
            journal: &self.journal,
        }
    }

    fn input(&self) -> CompletionInput<'_> {
        CompletionInput {
            epoch: self.rig.epoch,
            symbol: &self.rig.symbol,
            gate_generation: self.journal.gate().generation(),
        }
    }

    /// O1 and O2 of this run on two recorded samples of this epoch, O2 sent
    /// 6 s after O1's receipt, both a little before now.
    async fn observations(&self) -> Result<Observations> {
        let (s1, s2) = (Uuid::now_v7(), Uuid::now_v7());
        for sample in [s1, s2] {
            sqlx::query("INSERT INTO clock_samples (sample_id,tenant_id,venue_id,process_epoch,clock_domain,send_wall_seconds,send_wall_nanoseconds,send_tick_before,send_tick_after,receive_wall_seconds,receive_wall_nanoseconds,receive_tick_before,receive_tick_after,server_ms,theta2_ns,r_low_ns,r_high_ns,u2_ns,numeric_verdict,numeric_failures,algorithm_version,recorded_at) VALUES ($1,$2,$4,$3,ROW('boottime',$5::uuid,0,0)::budget_clock_domain_v38,1794614400,0,0,0,1794614400,0,0,0,0,-3589228800000000000,0,0,3589228800200000000,'invalid',1,1,now())")
                .bind(sample).bind(self.rig.tenant()).bind(self.rig.epoch).bind(SPOT).bind(Uuid::now_v7())
                .execute(&self.rig.pool).await?;
        }
        let clock = Clock::new(self.rig.epoch);
        let uid: u64 = self.run.uid.parse()?;
        let quote = self.run.quote_total;
        let expected = Expected {
            uid: &self.run.uid,
            quote_total: quote,
            epoch: self.rig.epoch,
            pair: &self.rig.symbol,
        };
        let qualified = |start, sample| {
            observation(clock.receipt(start, sample, uid, quote), &expected)
                .map_err(|refusal| anyhow!("{refusal:?}"))
        };
        let o1 = qualified(T1, s1)?;
        let o2 = qualified(T1 + TRIP + 20 + 6 * SECOND, s2)?;
        pair(o1, o2).map_err(|refusal| anyhow!("{refusal:?}"))
    }

    async fn version(&self) -> Result<i64> {
        Ok(sqlx::query_scalar(
            "SELECT version FROM accounting_state WHERE tenant_id = $1 AND venue_id = $2",
        )
        .bind(self.rig.tenant())
        .bind(SPOT)
        .fetch_one(&self.rig.pool)
        .await?)
    }

    /// The run's state and reason, its activation basis's state, and
    /// whether an account is bound to it.
    async fn rows(&self) -> Result<(String, Option<String>, String, bool)> {
        Ok(sqlx::query_as(
            "SELECT r.state, r.abandon_reason, b.state,
                    EXISTS (SELECT 1 FROM venue_accounts va WHERE va.cutover_id = r.cutover_id)
             FROM venue_cutovers r JOIN activation_bases b USING (tenant_id, venue_id, cutover_id)
             WHERE r.cutover_id = $1",
        )
        .bind(self.run.cutover_id)
        .fetch_one(&self.rig.pool)
        .await?)
    }

    async fn abandoned(&self, reason: &str) -> Result<()> {
        let rows = self.rows().await?;
        ensure!(
            rows == ("abandoned".into(), Some(reason.into()), "pending".into(), false),
            "{rows:?}"
        );
        ensure!(self.version().await? == self.run.v1 + 2, "completion's bump survived");
        Ok(())
    }

    /// A `system:` event of the tenant this month: G4's input.
    async fn event(&self, writer: &mut sqlx::PgConnection, stream: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO event_log (tenant_id, stream_key, seq, event_type, payload, occurred_at, ingested_at,
                 idempotency_key)
             VALUES ($1, $2, 1, 'test_input', '{}', now(), now(), gen_random_uuid()::TEXT)",
        )
        .bind(self.rig.tenant())
        .bind(stream)
        .execute(writer)
        .await?;
        Ok(())
    }
}

fn domain() -> ClockDomain {
    ClockDomain::new(Uuid::from_u128(1), -1, 7).unwrap()
}

/// One fixture domain whose wall is its tick plus a constant: 120 s before
/// now at tick 0, so each cut falls in the run's month (now's).
struct Clock {
    epoch: Uuid,
    wall0: i128,
}

impl Clock {
    fn new(epoch: Uuid) -> Self {
        let now = i128::from(Utc::now().timestamp_nanos_opt().unwrap());
        Self { epoch, wall0: now - 120 * SECOND }
    }

    fn capture(&self, tick: i128) -> RawClockCapture {
        let wall = self.wall0 + tick;
        RawClockCapture {
            epoch: self.epoch,
            wall_seconds: (wall / SECOND) as i64,
            wall_nanoseconds: (wall % SECOND) as u32,
            domain: domain(),
            before_ns: tick - 10,
            after_ns: tick + 10,
        }
    }

    fn receipt(&self, start: i128, sample: Uuid, uid: u64, quote: Decimal) -> ReadReceipt {
        let row = |asset: &str, free| SpotAccountBalance {
            asset: asset.into(),
            free,
            locked: Decimal::ZERO,
        };
        let handoff = start + 20;
        ReadReceipt {
            read: Read::Closed(SpotPreparedRead::Account),
            generation: 1,
            sample: Some((sample, U2)),
            send: self.capture(start),
            handoff: TickCapture::new(
                domain(),
                (handoff / SECOND) as i64,
                (handoff % SECOND) as i64,
            )
            .unwrap(),
            receive: self.capture(start + TRIP),
            status: 200,
            body: ReadBody::Closed(SpotReadBody::Account(SpotAccount {
                uid,
                can_trade: true,
                account_type: "SPOT".into(),
                permissions: vec!["SPOT".into()],
                balances: vec![row("BTC", Decimal::ZERO), row("USDT", quote)],
            })),
        }
    }
}

/// The venue side at completion: only O2's receipt judged again.
struct Holds(bool);

impl ObservationVenue for Holds {
    async fn account(&self, _deadline: Instant) -> Result<ReadReceipt, TimeError> {
        Err(TimeError::Venue)
    }

    fn still_holds(&self, _receipt: &ReadReceipt) -> Result<(), TimeError> {
        if self.0 {
            Ok(())
        } else {
            Err(TimeError::Native)
        }
    }
}

/// Until a session of the fixture database waits for `event` (an advisory
/// lock, `pg_sleep`).
async fn until_waiting(pool: &PgPool, event: &str) -> Result<()> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM pg_stat_activity
         WHERE datname = current_database() AND pid <> pg_backend_pid() AND wait_event = $1",
    )
    .bind(event)
    .fetch_one(pool)
    .await?
        == 0
    {
        ensure!(std::time::Instant::now() < deadline, "nothing waits for {event}");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    Ok(())
}

/// Killer of "completion writes outside its proof" and of a loosened
/// status: from `Done`, completion lands at v₁ + 3 with the run complete,
/// its activation certified and its account bound, and the status read
/// names that exact run complete; a second attempt finds it ended and writes
/// nothing more.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn completion_lands_at_v1_plus_3_and_reads_complete(pool: PgPool) -> Result<()> {
    let t = Ready::new(pool).await?;
    let observations = t.observations().await?;
    let done = enter(t.on(&t.rig.pool), t.input(), &t.run, &observations, &Holds(true)).await?;
    ensure!(
        done == Completed {
            cutover_id: t.run.cutover_id,
            version: t.run.v1 + 3
        }
    );
    ensure!(t.version().await? == t.run.v1 + 3);
    ensure!(t.rows().await? == ("complete".into(), None, "certified".into(), true));
    let read = status(&t.rig.pool, t.rig.tenant(), SPOT, t.run.cutover_id).await?;
    ensure!(read == RunStatus::Complete, "{read:?}");
    let other = status(&t.rig.pool, t.rig.tenant(), SPOT, Uuid::now_v7()).await?;
    ensure!(other == RunStatus::Absent);
    let again = enter(t.on(&t.rig.pool), t.input(), &t.run, &observations, &Holds(true)).await;
    ensure!(
        matches!(again, Err(CompletionRefusal::Run(Tx2Refusal::RunEnded(id))) if id == t.run.cutover_id),
        "{again:?}"
    );
    ensure!(t.version().await? == t.run.v1 + 3);
    Ok(())
}

#[cfg(feature = "crash-points")]
pub(in crate::cutover_tx) async fn complete_at_armed_crash_point(
    rig: Rig,
    streams: EventStreams,
    journal: OrderJournal,
) -> Result<()> {
    let run = read_pending(&rig.pool, rig.tenant(), SPOT)
        .await?
        .context("pending for completion")?;
    let t = Ready { rig, streams, journal, run };
    let observations = t.observations().await?;
    let result = enter(t.on(&t.rig.pool), t.input(), &t.run, &observations, &Holds(true)).await;
    anyhow::bail!("the completion child must die before its clean stop: {result:?}")
}

/// O2's receipt no longer holding immediately before the transaction
/// abandons `clock_invalid` with nothing else written.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_stale_o2_abandons_before_the_transaction(pool: PgPool) -> Result<()> {
    let t = Ready::new(pool).await?;
    let observations = t.observations().await?;
    let stale = enter(t.on(&t.rig.pool), t.input(), &t.run, &observations, &Holds(false)).await;
    ensure!(
        matches!(
            stale,
            Err(CompletionRefusal::Run(Tx2Refusal::Abandoned(AbandonReason::ClockInvalid)))
        ),
        "{stale:?}"
    );
    t.abandoned("clock_invalid").await
}

/// The same O2 qualified before acquisition but was invalidated while
/// completion waited for the existing shared key holder. No venue read
/// occurs inside the transaction and no version or certificate lands.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn invalidated_o2_while_waiting_abandons_at_the_write_boundary(pool: PgPool) -> Result<()> {
    struct ReceiptLifetime(AtomicBool);

    impl ObservationVenue for ReceiptLifetime {
        async fn account(&self, _deadline: Instant) -> Result<ReadReceipt, TimeError> {
            panic!("the completion transaction must not read the venue")
        }

        fn still_holds(&self, _receipt: &ReadReceipt) -> Result<(), TimeError> {
            if self.0.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Holds(false).still_holds(_receipt)
            }
        }
    }
    let t = Ready::new(pool).await?;
    let observations = t.observations().await?;
    let mut holder = t.rig.pool.begin().await?;
    sqlx::query(PARTICIPATE).execute(&mut *holder).await?;
    let freshness = ReceiptLifetime(AtomicBool::new(true));
    let completing = enter(t.on(&t.rig.pool), t.input(), &t.run, &observations, &freshness);
    let releasing = async {
        until_waiting(&t.rig.pool, "advisory").await?;
        freshness.0.store(false, Ordering::SeqCst);
        holder.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (result, released) = tokio::join!(completing, releasing);
    released?;
    ensure!(
        matches!(
            result,
            Err(CompletionRefusal::Run(Tx2Refusal::Abandoned(AbandonReason::ClockInvalid)))
        ),
        "{result:?}"
    );
    t.abandoned("clock_invalid").await
}

/// Killers of "lock not exclusive", "read before the lock" and "version
/// check dropped": a participant holding the key shared when completion asks
/// for it, having written a G4 input (a `system:` event) or bumped the
/// version, makes completion wait for its `COMMIT`; completion's read after
/// the grant sees it and abandons (`generation_changed`, `version_mismatch`)
/// with its own bump rolled back.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn completion_waits_for_a_shared_writer_and_abandons_on_what_it_wrote(
    pool: PgPool,
) -> Result<()> {
    assert_shared_writer_refusal(pool, false).await
}

#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn completion_waits_for_a_shared_writer_and_refuses_a_moved_version(
    pool: PgPool,
) -> Result<()> {
    assert_shared_writer_refusal(pool, true).await
}

async fn assert_shared_writer_refusal(pool: PgPool, bump: bool) -> Result<()> {
    let t = Ready::new(pool).await?;
    let observations = t.observations().await?;
    let mut writer = t.rig.pool.begin().await?;
    if bump {
        t.rig.accounting.advance(&mut writer).await?;
    } else {
        sqlx::query(PARTICIPATE).execute(&mut *writer).await?;
        t.event(&mut writer, "system:test_input").await?;
    }
    let completing = enter(t.on(&t.rig.pool), t.input(), &t.run, &observations, &Holds(true));
    let releasing = async {
        until_waiting(&t.rig.pool, "advisory").await?;
        writer.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (completed, released) = tokio::join!(completing, releasing);
    released?;
    let reason = if bump {
        AbandonReason::VersionMismatch
    } else {
        AbandonReason::GenerationChanged
    };
    ensure!(
        matches!(&completed, Err(CompletionRefusal::Run(Tx2Refusal::Abandoned(r))) if *r == reason),
        "{completed:?}"
    );
    let rows = t.rows().await?;
    ensure!(rows == ("abandoned".into(), Some(reason.as_str().into()), "pending".into(), false));
    let expected = t.run.v1 + 2 + i64::from(bump);
    ensure!(t.version().await? == expected, "completion's bump survived");
    Ok(())
}

/// Killer of "no interleaving during completion" broken: while completion
/// holds the key exclusive (held inside its checkpoint insert by a test-only
/// slow trigger), an append's try-lock is refused at once, and a blocking
/// participant is granted only after completion's `COMMIT`: its first read
/// after the key already sees the run complete. Completion itself certifies.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn no_participant_interleaves_with_completion(pool: PgPool) -> Result<()> {
    let t = Ready::new(pool).await?;
    let observations = t.observations().await?;
    sqlx::raw_sql(
        "CREATE FUNCTION test_slow_checkpoint() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN PERFORM pg_sleep(1); RETURN NEW; END $$;
         CREATE TRIGGER test_slow_checkpoint BEFORE INSERT ON cash_checkpoints
         FOR EACH ROW EXECUTE FUNCTION test_slow_checkpoint();",
    )
    .execute(&t.rig.pool)
    .await?;
    let completing = enter(t.on(&t.rig.pool), t.input(), &t.run, &observations, &Holds(true));
    let racing = async {
        until_waiting(&t.rig.pool, "PgSleep").await?;
        let mut append = t.rig.pool.begin().await?;
        let held: bool = sqlx::query_scalar(TRY_PARTICIPATE).fetch_one(&mut *append).await?;
        append.rollback().await?;
        let mut writer = t.rig.pool.begin().await?;
        sqlx::query(PARTICIPATE).execute(&mut *writer).await?;
        let seen: String =
            sqlx::query_scalar("SELECT state FROM venue_cutovers WHERE cutover_id = $1")
                .bind(t.run.cutover_id)
                .fetch_one(&mut *writer)
                .await?;
        t.event(&mut writer, "system:test_input").await?;
        writer.commit().await?;
        Ok::<_, anyhow::Error>((held, seen))
    };
    let (completed, raced) = tokio::join!(completing, racing);
    let (held, seen) = raced?;
    ensure!(!held, "an append took the key while completion held it");
    ensure!(seen == "complete", "a participant was granted before completion's COMMIT");
    ensure!(completed.is_ok(), "{completed:?}");
    ensure!(t.rows().await? == ("complete".into(), None, "certified".into(), true));
    Ok(())
}

/// Killer of an unbounded key wait: a shared holder that never commits
/// keeps completion's exclusive request past its 2 s `lock_timeout`; the
/// attempt ends there, nothing landed, and the run is abandoned `timeout`
/// while the holder still holds the key (abandonment takes none).
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_exclusive_wait_expires_at_its_bound(pool: PgPool) -> Result<()> {
    let t = Ready::new(pool).await?;
    let observations = t.observations().await?;
    let mut holder = t.rig.pool.begin().await?;
    sqlx::query(PARTICIPATE).execute(&mut *holder).await?;
    let started = std::time::Instant::now();
    let expired = enter(t.on(&t.rig.pool), t.input(), &t.run, &observations, &Holds(true)).await;
    let waited = started.elapsed();
    ensure!(
        matches!(
            expired,
            Err(CompletionRefusal::Run(Tx2Refusal::Abandoned(AbandonReason::Timeout)))
        ),
        "{expired:?}"
    );
    ensure!(
        waited >= std::time::Duration::from_secs(2) && waited < std::time::Duration::from_secs(10),
        "{waited:?}"
    );
    holder.rollback().await?;
    t.abandoned("timeout").await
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

/// Observe the application's IO spans independently of the wire proxy.
struct IoCount(std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for IoCount {
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        _: &tracing::Id,
        _: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let meta = attrs.metadata();
        if meta.target() == "robson_operation" && meta.name() == "operation_io" {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Killer of "an uncertain COMMIT abandoned or treated as failed": the real
/// answer to completion's `COMMIT` is dropped; the attempt is `Uncertain`
/// and abandons nothing; the status read names the exact run complete, at
/// v₁ + 3.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_lost_completion_ack_is_uncertain_and_reads_complete(pool: PgPool) -> Result<()> {
    use tracing::instrument::WithSubscriber as _;
    use tracing_subscriber::prelude::*;

    let t = Ready::new(pool).await?;
    let observations = t.observations().await?;
    let (proxy, proxied) = proxied_pool(&t.rig.pool).await?;
    proxy.enable_query_trace(32);
    proxy.set_mode(ProxyMode::DropCommitAckOf("INSERT INTO public.venue_accounts"));
    let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // tracing-core 0.1.36's JustOne callsite path asks the registering
    // thread's default. An unobserved peer can otherwise cache NEVER while
    // this local tally is the only registered dispatcher; retain a second
    // registered, never-installed dispatcher until the real one drops.
    let registration_guard = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let tally = tracing::Dispatch::new(tracing_subscriber::registry().with(IoCount(count.clone())));
    let lost = enter(t.on(&proxied), t.input(), &t.run, &observations, &Holds(true))
        .with_subscriber(tally)
        .await;
    drop(registration_guard);
    ensure!(
        matches!(lost, Err(CompletionRefusal::Uncertain(id)) if id == t.run.cutover_id),
        "{lost:?}"
    );
    ensure!(proxy.stats().commit_acks_dropped == 1 && proxy.mode() == ProxyMode::Pass);
    let queries = proxy.query_trace();
    let commands: Vec<_> = queries.iter().map(|q| q.trim()).filter(|q| !q.is_empty()).collect();
    let spans = count.load(Ordering::Relaxed);
    ensure!(commands.len() == 8 && spans == 8, "spans {spans}: {commands:#?}");
    ensure!(commands[0] == "BEGIN ISOLATION LEVEL READ COMMITTED");
    ensure!(commands[2] == robson_eventlog::certificate::EXCLUSIVE);
    ensure!(commands[5].contains("INSERT INTO public.venue_accounts"));
    ensure!(commands[6].starts_with("INSERT INTO public.cash_checkpoints"));
    ensure!(commands[7] == "COMMIT");
    let read = status(&t.rig.pool, t.rig.tenant(), SPOT, t.run.cutover_id).await?;
    ensure!(read == RunStatus::Complete, "{read:?}");
    ensure!(t.rows().await? == ("complete".into(), None, "certified".into(), true));
    ensure!(t.version().await? == t.run.v1 + 3);
    Ok(())
}
