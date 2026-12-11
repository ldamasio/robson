//! Flagged journal statements, isolated to keep the legacy debug frame small.
use std::time::{Duration, Instant};

use robson_eventlog::certificate::{participate, Participating};
use robson_exec::order_journal::{CommitFailure, JournalBatch};
use sqlx::{pool::PoolConnection, Connection, PgConnection, Postgres, Transaction};
use tracing::Instrument as _;

use super::{PgJournalBackend, RetiringConnection, RollbackObservation};
use crate::{
    balance_accounting::{BalanceAccounting, GenerationCell},
    ledger_connection::LedgerConnection,
    spot_order_set_store::JournalGeneration,
};

/// Transaction-local server bounds, the first statement of every balance
/// journal transaction: lock and statement timeouts from one statement budget.
const BOUNDS: &str = "SELECT set_config('lock_timeout', $1, true), set_config('statement_timeout', $1, true), set_config('idle_in_transaction_session_timeout', '1s', true)";

/// The journal's accounting bump (v16 §3.7.3): conditional on `$3` when
/// given, else unconditional.
pub(super) const ACCOUNTING_BUMP: &str = "UPDATE accounting_state SET version = version + 1 WHERE tenant_id = $1 AND venue_id = $2 AND ($3::BIGINT IS NULL OR version = $3) RETURNING version";

/// The authorization transaction's server bounds (8l PLAN-r4 §6.8 step 2):
/// a lost client's row is released by the 1 s idle bound.
const AUTHORIZATION_BOUNDS: &str = "SELECT set_config('lock_timeout', '200ms', true), set_config('statement_timeout', '500ms', true), set_config('idle_in_transaction_session_timeout', '1s', true)";

/// The venue's accounting row, held for the authorization (8l-7b).
const AUTHORIZATION_ROW: &str =
    "SELECT version FROM accounting_state WHERE (tenant_id, venue_id) = ($1, $2) FOR UPDATE";

/// The authorization's client deadline, from acquire to the end of ROLLBACK.
const AUTHORIZATION_DEADLINE: Duration = Duration::from_secs(1);

fn known(error: sqlx::Error) -> CommitFailure {
    CommitFailure::Known(error.to_string())
}

/// Leave room for COMMIT and account for time already spent
/// acquiring/beginning.
fn statement_budget(bound: Duration, elapsed: Duration) -> Result<Duration, CommitFailure> {
    let remaining = bound.saturating_sub(elapsed).saturating_sub(Duration::from_millis(100));
    let budget = remaining.min(Duration::from_millis(300));
    if budget < Duration::from_millis(20) {
        return Err(CommitFailure::Known("balance journal commit budget exhausted".to_string()));
    }
    Ok(budget)
}

/// A journal transaction's connection. The legacy journal keeps its graceful
/// close; a balance account's is dropped raw, as its batch commit's is.
pub(super) enum JournalConnection {
    Legacy(RetiringConnection),
    Balance(LedgerConnection),
}

impl JournalConnection {
    pub(super) fn connection(&mut self) -> &mut PgConnection {
        match self {
            Self::Legacy(held) => &mut held.connection,
            Self::Balance(held) => held.connection(),
        }
    }

    pub(super) fn finish(&mut self) {
        match self {
            Self::Legacy(held) => held.finished = true,
            Self::Balance(held) => held.finished = true,
        }
    }
}

impl PgJournalBackend {
    pub(super) fn hold(&self, connection: PoolConnection<Postgres>) -> JournalConnection {
        if self.balance_account {
            JournalConnection::Balance(LedgerConnection::new(connection))
        } else {
            JournalConnection::Legacy(RetiringConnection { connection, finished: false })
        }
    }

    /// A raw-dropped balance transaction sends no ROLLBACK, so none is
    /// observed for it.
    pub(super) fn rollback_observation(&self) -> RollbackObservation {
        let mut observation = RollbackObservation::new();
        if self.balance_account {
            observation.disarm();
        }
        observation
    }

    /// A balance account bounds its incident, suspension and release
    /// transactions on the server first, as it does a batch commit, so one that
    /// stalls or is abandoned cannot hold its locks past the statement budget
    /// of the caller's `bound`. The legacy journal sends nothing here.
    pub(super) async fn bound_auxiliary(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        bound: Duration,
        started: Instant,
    ) -> Result<(), String> {
        if !self.balance_account {
            return Ok(());
        }
        let Ok(budget) = statement_budget(bound, started.elapsed()) else {
            return Err("balance journal statement budget exhausted".to_string());
        };
        sqlx::query(BOUNDS)
            .bind(format!("{}ms", budget.as_millis()))
            .execute(&mut **tx)
            .instrument(
                tracing::info_span!(target: "robson_operation", "operation_io", io_kind = 1_u64),
            )
            .await
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Share the order-set owner's cell (ADR-0056 step 8l-4): the generation
    /// the owner publishes is the one these auxiliary writes advance.
    pub(crate) fn with_accounting_generation(mut self, generation: &GenerationCell) -> Self {
        self.accounting_generation = generation.clone();
        self
    }

    /// After its bounds and the certificate's key, a balance account's
    /// incident, suspension and release transaction bumps the accounting
    /// version and advances the generation in the owner's cell (ADR-0056 step
    /// 8l-4): two statements, one when none is installed. The legacy journal
    /// sends nothing here.
    pub(super) async fn advance_auxiliary(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        key: &Participating,
    ) -> Result<(), String> {
        if !self.balance_account {
            return Ok(());
        }
        BalanceAccounting::for_journal(self.tenant_id, &self.accounting_generation)
            .advance_participating(tx, key)
            .await
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// A balance entry's authorization (ADR-0056 step 8l-7b; 8l PLAN-r4
    /// §6.8): `BEGIN`, the bounds, the certificate's shared key, the venue's
    /// accounting row `FOR UPDATE`, `decide()` with the row held only if its
    /// version is `expected`, then `ROLLBACK`; five statements (§7.2's four
    /// plus 8m's key) under one 1 s deadline on the journal's pool. On any
    /// error or expiry the connection is retired (dropped raw,
    /// never returned to the pool) before this returns, so no open
    /// transaction or row lock reaches a retry; the server releases the row of
    /// a lost client by its idle bound.
    pub(super) async fn authorize_balance_entry(
        &self,
        venue_id: &str,
        expected: i64,
        decide: &mut (dyn FnMut() -> bool + Send),
    ) -> Result<(), String> {
        if !self.balance_account {
            return Err("not a balance-account journal".to_string());
        }
        let work = self.authorization_transaction(venue_id, expected, decide);
        match tokio::time::timeout(AUTHORIZATION_DEADLINE, work).await {
            Ok(result) => result,
            Err(_) => Err("no answer within the authorization's 1 s deadline".to_string()),
        }
    }

    /// The authorization's transaction, under its caller's deadline: the
    /// bounds, the certificate's shared key before the row lock (8m PLAN-r4
    /// §6.7, as every accounting row lock), the row, `decide`, ROLLBACK.
    async fn authorization_transaction(
        &self,
        venue_id: &str,
        expected: i64,
        decide: &mut (dyn FnMut() -> bool + Send),
    ) -> Result<(), String> {
        let connection = self.pool.acquire().await.map_err(|e| e.to_string())?;
        let mut held = LedgerConnection::new(connection);
        let span = |io_kind: u64| tracing::info_span!(target: "robson_operation", "operation_io", io_kind = io_kind);
        let mut tx =
            held.connection().begin().instrument(span(2)).await.map_err(|e| e.to_string())?;
        sqlx::query(AUTHORIZATION_BOUNDS)
            .execute(&mut *tx)
            .instrument(span(1))
            .await
            .map_err(|e| e.to_string())?;
        let _key = participate(&mut tx).await.map_err(|e| e.to_string())?;
        let version: Option<i64> = sqlx::query_scalar(AUTHORIZATION_ROW)
            .bind(self.tenant_id)
            .bind(venue_id)
            .fetch_optional(&mut *tx)
            .instrument(span(1))
            .await
            .map_err(|e| e.to_string())?;
        match version {
            None => return Err("no accounting row".to_string()),
            Some(version) if version != expected => {
                return Err(format!(
                    "the accounting version is {version}, not the expected {expected}"
                ));
            },
            Some(_) => {},
        }
        if !decide() {
            return Err("refused at its ticket".to_string());
        }
        tx.rollback()
            .instrument(span(3))
            .await
            .map_err(|e| format!("ending the transaction: {e}"))?;
        held.finished = true;
        Ok(())
    }

    pub(super) async fn commit_balance(
        &self,
        batch: &JournalBatch,
        started: Instant,
        bound: Duration,
        projection: Option<&JournalGeneration>,
    ) -> Result<(), CommitFailure> {
        let connection = self.pool.acquire().await.map_err(known)?;
        let mut write = LedgerConnection::new(connection);
        // Same operation_io spans as the unflagged commit path, so the
        // operation's database attempts include the balance statements.
        let mut tx = write
            .connection()
            .begin()
            .instrument(
                tracing::info_span!(target: "robson_operation", "operation_io", io_kind = 2_u64),
            )
            .await
            .map_err(known)?;
        let version = Box::pin(self.prepare_accounting_write(
            &batch.intent.venue_id,
            batch.balance.as_ref().and_then(|balance| balance.expected_version),
            bound,
            &mut tx,
            started,
        ))
        .await?;
        let prior = self.write(batch, &mut tx).await?;
        if let Some(generation) = projection {
            Box::pin(
                self.maintain_order_set(generation, batch, version, prior, &mut tx, started, bound),
            )
            .await?;
        }
        // Preserve J's existing conservative COMMIT classification.
        tx.commit()
            .instrument(
                tracing::info_span!(target: "robson_operation", "operation_io", io_kind = 3_u64),
            )
            .await
            .map_err(|e| CommitFailure::Uncertain(e.to_string()))?;
        write.finished = true;
        Ok(())
    }

    /// The bounds, the certificate's shared key, then the version bump: from
    /// `expected` only when given (a balance entry's strict pre-send commit,
    /// ADR-0056 step 8l-7, v16 §3.7.3 step 1), else unconditional. A moved
    /// version is `Known`: nothing of the batch was written yet.
    pub(super) async fn prepare_accounting_write(
        &self,
        venue_id: &str,
        expected: Option<i64>,
        commit_bound: Duration,
        tx: &mut Transaction<'_, Postgres>,
        started: Instant,
    ) -> Result<i64, CommitFailure> {
        let timeout =
            format!("{}ms", statement_budget(commit_bound, started.elapsed())?.as_millis());
        sqlx::query(BOUNDS)
            .bind(timeout)
            .execute(&mut **tx)
            .instrument(
                tracing::info_span!(target: "robson_operation", "operation_io", io_kind = 1_u64),
            )
            .await
            .map_err(known)?;
        // The certificate's shared key before the row lock (8m PLAN-r4 §6.7),
        // its wait bounded by the bounds above.
        let _key = participate(tx).await.map_err(known)?;
        let version = sqlx::query_scalar::<_, i64>(ACCOUNTING_BUMP)
            .bind(self.tenant_id)
            .bind(venue_id)
            .bind(expected)
            .fetch_optional(&mut **tx)
            .instrument(
                tracing::info_span!(target: "robson_operation", "operation_io", io_kind = 1_u64),
            )
            .await
            .map_err(known)?;
        version.ok_or_else(|| {
            CommitFailure::Known(match expected {
                Some(_) => "the accounting version moved since the budget decision".to_string(),
                None => "balance journal has no accounting row".to_string(),
            })
        })
    }

    pub(super) async fn write_balance(
        &self,
        batch: &JournalBatch,
        tx: &mut Transaction<'_, Postgres>,
        clock: Option<&super::clocked::Prepared>,
    ) -> Result<Vec<super::clocked::ClockReceipt>, CommitFailure> {
        let Some(balance) = &batch.balance else {
            return Ok(Vec::new());
        };
        let intent = &batch.intent;
        let mut receipts = Vec::new();
        if let Some(clock) = clock {
            // Replaces the five-field insert: inserting a NULL clock first
            // would make the immutable row conflict with the receipt.
            receipts = Box::pin(self.insert_clocks(batch, clock, tx)).await?;
        } else if !batch.attempts.is_empty() {
            let ids: Vec<_> = batch.attempts.iter().map(|attempt| attempt.attempt_id).collect();
            let created: Vec<_> = batch.attempts.iter().map(|attempt| attempt.created_at).collect();
            sqlx::query(
                "INSERT INTO spot_intent_clock (attempt_id, intent_id, tenant_id, venue_id, attempt_created_at) \
                 SELECT id, $2, $3, $4, created_at FROM UNNEST($1::uuid[], $5::timestamptz[]) AS incoming(id, created_at) \
                 ON CONFLICT (attempt_id) DO NOTHING",
            ).bind(ids).bind(intent.intent_id).bind(self.tenant_id).bind(&intent.venue_id)
                .bind(created).execute(&mut **tx)
                .instrument(tracing::info_span!(target: "robson_operation", "operation_io", io_kind = 1_u64))
                .await.map_err(known)?;
        }
        if let Some(admission) = &balance.admission {
            sqlx::query(
                "SELECT balance_leg_admit($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22,$23,$24)",
            ).bind(self.tenant_id).bind(&intent.venue_id).bind(&intent.account_scope)
                .bind(&admission.symbol).bind(admission.position_id).bind(intent.intent_id)
                .bind(admission.decided_month).bind(admission.taker_bps).bind(admission.gap_bps)
                .bind(admission.notional_margin_bps).bind(admission.min_notional).bind(admission.lot_step)
                .bind(&admission.fee_asset_policy).bind(&admission.envelope_source).bind(admission.envelope_as_of)
                .bind(&admission.envelope_hash).bind(admission.planned_qty).bind(admission.requested_qty)
                .bind(admission.reference_price).bind(admission.remainder_reserve).bind(admission.admission_charge)
                .bind(admission.initial_trigger).bind(intent.created_at).bind(balance.handed_off)
                .execute(&mut **tx)
                .instrument(tracing::info_span!(target: "robson_operation", "operation_io", io_kind = 1_u64))
                .await.map_err(known)?;
        }
        Ok(receipts)
    }
}

#[cfg(test)]
#[path = "order_journal_authorization_pg_tests.rs"]
mod authorization_pg_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn balance_statement_budget_counts_acquisition_and_reserves_commit_time() {
        let ms = Duration::from_millis;
        assert_eq!(statement_budget(ms(500), ms(0)), Ok(ms(300)));
        assert_eq!(statement_budget(ms(500), ms(240)), Ok(ms(160)));
        assert_eq!(statement_budget(ms(500), ms(380)), Ok(ms(20)));
        assert!(matches!(statement_budget(ms(500), ms(381)), Err(CommitFailure::Known(_))));
        assert!(statement_budget(ms(50), ms(0)).is_err());
        assert!(statement_budget(ms(500), ms(600)).is_err());
    }
}
