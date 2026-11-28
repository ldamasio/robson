//! The daemon's one cutover certificate task (ADR-0056 step 8m-6; 8m PLAN-r4
//! §6.1 transition, §6.2, §6.3, §6.5, §6.11.9): what `GET /venue/cutover` and
//! `POST /venue/cutover/certify` (`api/cutover.rs`) run.
//!
//! - [`CutoverCertificate::show`]: the database part of the report (one READ
//!   ONLY snapshot) first, then the venue part from the injected
//!   [`CutoverEvidence`], evaluated with this process's gate, journal and
//!   stream memory. A green report's hash becomes the latest one shown; a POST
//!   of any other hash is refused before any work.
//! - [`CutoverCertificate::submit`]: single flight (`busy`), refused while the
//!   daemon stops (`stopping`), then one worker task that owns the flight for
//!   its whole run, so an HTTP disconnect never cancels a transaction midway.
//!   The handler awaits its outcome for at most [`CERTIFY_AWAIT`]; the worker
//!   runs on and [`CutoverCertificate::join`] lets the stop wait for it.
//! - A new run is 8m-4's tx1 (which re-reads the database part in its own
//!   snapshot and refuses unless the fresh report passes at the approved hash),
//!   tx2, then 8m-5's O1, O2 and completion; a resume is 8m-4's resume (fresh
//!   checks, the version as arbiter) then completion; an abandonment ends the
//!   venue's named pending run with reason `operator`. The gate generation is
//!   captured once when the worker starts and used by every step.
//! - An unanswered `COMMIT` is never guessed: the exact run's state is read
//!   back ([`completion::status`]) and answered as it is.
//! - A complete run is followed by a clean stop ([`STOP_CAUSE`]); the gate's
//!   `ReadOnly(cutover)` refusal is never lifted in process, and the restart
//!   reads `complete`.
//!
//! The service is composed only in cutover mode, on a balance account, with
//! the venue evidence of PS's read owner; nothing here builds venue evidence.
//! Inert: no production composition constructs it yet.
use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use async_trait::async_trait;
use chrono::Utc;
use robson_domain::Symbol;
use robson_exec::order_journal::OrderJournal;
use serde::Serialize;
use serde_json::Value;
use sqlx::PgPool;
use tokio::{sync::oneshot, task::JoinHandle, time::Instant};
use uuid::Uuid;

use crate::{
    balance_accounting::BalanceAccounting,
    cutover_observation::ObservationVenue,
    cutover_report::{self, Report, RuntimeFacts, VenueFacts},
    cutover_tx::{
        tx1,
        tx2::{
            self,
            completion::{self, CompletionInput, CompletionRefusal, RunStatus},
            AbandonReason, ResumeInput, Tx2Context, Tx2Done, Tx2Refusal,
        },
        Tx1Input, Tx1Refusal,
    },
    event_streams::EventStreams,
    stop::StopRequest,
    venue_clock_http::TimeError,
    venue_clock_owner::reads::ReadReceipt,
};

#[cfg(test)]
#[path = "cutover_certificate_tests.rs"]
mod tests;

/// How long a certify request awaits its run's outcome (PLAN-r4 §6.3).
pub(crate) const CERTIFY_AWAIT: Duration = Duration::from_secs(90);
/// The clean stop's cause after a complete run (§6.1 transition).
pub(crate) const STOP_CAUSE: &str = "cutover_complete";
/// The report's database read and a run's own reads, each.
const READ_BOUND: Duration = Duration::from_secs(5);

/// The venue side of the certificate, injected: PS's budgeted read owner in
/// production, fixtures in tests. It reads only.
#[async_trait]
pub(crate) trait CutoverEvidence: Send + Sync {
    /// The report's venue part (C1-C6), each read fresh; a failed or partial
    /// read is its check's failure, never a value.
    async fn venue(&self) -> VenueFacts;

    /// One O1/O2 ACCOUNT observation on its own fresh TIME sample (21).
    async fn account(&self, deadline: Instant) -> Result<ReadReceipt, TimeError>;

    /// The receipt's EOF check again now: it only refuses.
    fn still_holds(&self, receipt: &ReadReceipt) -> Result<(), TimeError>;
}

/// 8m-5's observation port over the injected evidence.
struct Observing<'a>(&'a dyn CutoverEvidence);

impl ObservationVenue for Observing<'_> {
    async fn account(&self, deadline: Instant) -> Result<ReadReceipt, TimeError> {
        self.0.account(deadline).await
    }

    fn still_holds(&self, receipt: &ReadReceipt) -> Result<(), TimeError> {
        self.0.still_holds(receipt)
    }
}

/// What a certify request asks for (the strict body's three shapes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Command {
    /// A new run at the approved report.
    Certify { report_hash: String },
    /// The venue's pending run, named.
    Resume(Uuid),
    /// The operator's abandonment of the venue's pending run, named.
    Abandon(Uuid),
}

/// How a run (or its refusal) ended, as the endpoint answers it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub(crate) enum Outcome {
    /// Complete at v₁ + 3 (when this process saw the `COMMIT` answered); the
    /// daemon stops cleanly to restart in ordinary mode.
    Complete {
        cutover_id: Uuid,
        #[serde(skip_serializing_if = "Option::is_none")]
        version: Option<i64>,
    },
    /// The operator's abandonment landed.
    Abandoned {
        cutover_id: Uuid,
        abandon_reason: &'static str,
    },
    /// A `COMMIT` went unanswered; `state` is the run's as read after it
    /// (`absent`, `pending`, `abandoned` or `unknown` when unreadable).
    Uncertain {
        cutover_id: Uuid,
        state: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        abandon_reason: Option<String>,
    },
    /// Refused; a run that a refusal abandoned names its reason. After
    /// `report_changed`, the fresh report when it could be read.
    Refused {
        error: &'static str,
        detail: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cutover_id: Option<Uuid>,
        #[serde(skip_serializing_if = "Option::is_none")]
        abandon_reason: Option<&'static str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        report: Option<Value>,
    },
}

impl Outcome {
    fn refused(error: &'static str, detail: impl Into<String>) -> Self {
        Self::Refused {
            error,
            detail: detail.into(),
            cutover_id: None,
            abandon_reason: None,
            report: None,
        }
    }

    fn of_run(mut self, run: Option<Uuid>) -> Self {
        if let Self::Refused { cutover_id, .. } = &mut self {
            *cutover_id = run;
        }
        self
    }

    fn because(mut self, reason: Option<&'static str>) -> Self {
        if let Self::Refused { abandon_reason, .. } = &mut self {
            *abandon_reason = reason;
        }
        self
    }

    fn with_report(mut self, fresh: Option<Value>) -> Self {
        if let Self::Refused { report, .. } = &mut self {
            *report = fresh;
        }
        self
    }

    /// The refusal's error, if it is one.
    pub(crate) fn error(&self) -> Option<&'static str> {
        match self {
            Self::Refused { error, .. } => Some(error),
            _ => None,
        }
    }
}

/// What `GET /venue/cutover` shows.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Shown {
    /// `no_certificate`, or the venue's run's state: its complete run, else
    /// its pending one, else its last abandoned one.
    pub(crate) state: String,
    pub(crate) run: Option<Value>,
    /// Whether a certify run of this process is in flight now.
    pub(crate) running: bool,
    /// The last run of this process, as it ended.
    pub(crate) last: Option<Outcome>,
    pub(crate) passed: bool,
    pub(crate) report: Report,
}

/// Why a report was not shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShowRefusal {
    /// Another report read of this process is in flight.
    Busy,
    /// The database part could not be read within its bound.
    Unavailable,
}

/// One cutover-mode balance daemon's certificate service.
pub(crate) struct CutoverCertificate {
    pub(crate) pool: PgPool,
    pub(crate) accounting: BalanceAccounting,
    /// This process's epoch: the report's C7, tx1's run, O1 and O2 are its.
    pub(crate) epoch: Uuid,
    /// The operated pair.
    pub(crate) symbol: Symbol,
    pub(crate) journal: Arc<OrderJournal>,
    pub(crate) streams: Arc<EventStreams>,
    pub(crate) evidence: Arc<dyn CutoverEvidence>,
    /// The daemon's stop: asked after a complete run, and refusing new runs
    /// once asked.
    pub(crate) stop: StopRequest,
    /// The single flight, owned by the run's worker.
    pub(crate) flight: Arc<tokio::sync::Mutex<()>>,
    /// One report read at a time (73 weight each).
    pub(crate) reading: tokio::sync::Mutex<()>,
    /// The latest green report's hash this process showed.
    pub(crate) latest: Mutex<Option<String>>,
    /// The last run's outcome.
    pub(crate) last: Mutex<Option<Outcome>>,
    /// The last run's worker, for the stop to join.
    pub(crate) worker: Mutex<Option<JoinHandle<()>>>,
}

fn held<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl CutoverCertificate {
    /// The service with no run yet.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        pool: PgPool,
        accounting: BalanceAccounting,
        epoch: Uuid,
        symbol: Symbol,
        journal: Arc<OrderJournal>,
        streams: Arc<EventStreams>,
        evidence: Arc<dyn CutoverEvidence>,
        stop: StopRequest,
    ) -> Self {
        Self {
            pool,
            accounting,
            epoch,
            symbol,
            journal,
            streams,
            evidence,
            stop,
            flight: Arc::default(),
            reading: tokio::sync::Mutex::default(),
            latest: Mutex::default(),
            last: Mutex::default(),
            worker: Mutex::default(),
        }
    }

    /// C7's process memory now.
    fn runtime(&self) -> RuntimeFacts {
        RuntimeFacts {
            incidents: self.journal.gate().open_incidents().len(),
            latch: self.journal.latch_set(),
            suspended: usize::from(self.streams.any_suspended()),
        }
    }

    fn ctx(&self) -> Tx2Context<'_> {
        Tx2Context {
            pool: &self.pool,
            accounting: &self.accounting,
            streams: &*self.streams,
            journal: &*self.journal,
        }
    }

    fn venue_id(&self) -> &str {
        self.accounting.venue.as_str()
    }

    /// The report on the database part's snapshot and the venue part read
    /// after it; a green one's hash becomes the latest shown.
    async fn report(&self, venue: Option<&VenueFacts>) -> Result<(Report, Option<Value>), ()> {
        let tenant = self.accounting.tenant_id;
        let read = cutover_report::read_database(&self.pool, tenant, self.venue_id(), self.epoch);
        let facts = match tokio::time::timeout(READ_BOUND, read).await {
            Ok(Ok(facts)) => facts,
            Ok(Err(error)) => {
                tracing::warn!(%error, "cutover report: database part unreadable");
                return Err(());
            },
            Err(_) => {
                tracing::warn!("cutover report: database part exceeded its bound");
                return Err(());
            },
        };
        let fresh;
        let venue = match venue {
            Some(venue) => venue,
            None => {
                fresh = self.evidence.venue().await;
                &fresh
            },
        };
        let report =
            cutover_report::evaluate(&facts, venue, self.runtime(), &self.symbol, Utc::now());
        if report.passed() {
            *held(&self.latest) = Some(report.hash.clone());
        }
        Ok((report, facts.run))
    }

    /// `GET /venue/cutover`: the venue's run and a fresh report. A complete
    /// run seen by this cutover-mode process asks for the clean stop.
    pub(crate) async fn show(&self) -> Result<Shown, ShowRefusal> {
        let Ok(_reading) = self.reading.try_lock() else {
            return Err(ShowRefusal::Busy);
        };
        let (report, run) = self.report(None).await.map_err(|()| ShowRefusal::Unavailable)?;
        let state = run
            .as_ref()
            .and_then(|run| run["state"].as_str())
            .unwrap_or("no_certificate")
            .to_string();
        if state == "complete" {
            self.stop.ask_by(Instant::now(), STOP_CAUSE);
        }
        Ok(Shown {
            state,
            run,
            running: self.flight.try_lock().is_err(),
            last: held(&self.last).clone(),
            passed: report.passed(),
            report,
        })
    }

    /// Hand `command` to one worker, or refuse it with nothing done: the
    /// daemon stopping, a run in flight, or a hash that is not the latest
    /// green one shown. The receiver gets the run's outcome.
    pub(crate) fn submit(
        self: &Arc<Self>,
        command: Command,
        subject: String,
    ) -> Result<oneshot::Receiver<Outcome>, Outcome> {
        // Keep admission and registration serialized with the stop's join.
        let mut registered = held(&self.worker);
        if self.stop.is_asked() {
            return Err(Outcome::refused("stopping", "the daemon is stopping"));
        }
        let Ok(flight) = Arc::clone(&self.flight).try_lock_owned() else {
            return Err(Outcome::refused("busy", "a cutover run is in flight"));
        };
        if let Command::Certify { report_hash } = &command {
            if held(&self.latest).as_deref() != Some(report_hash.as_str()) {
                return Err(Outcome::refused(
                    "report_changed",
                    "not the latest green report shown; GET /venue/cutover again",
                ));
            }
        }
        let generation = self.journal.gate().generation();
        let (answer, outcome) = oneshot::channel();
        let this = Arc::clone(self);
        let worker = tokio::spawn(async move {
            tracing::info!(?command, %subject, "cutover run started");
            let ended = this.work(command, generation).await;
            match &ended {
                Outcome::Refused { .. } | Outcome::Uncertain { .. } => {
                    tracing::warn!(outcome = ?ended, %subject, "cutover run ended short")
                },
                _ => tracing::info!(outcome = ?ended, %subject, "cutover run ended"),
            }
            *held(&this.last) = Some(ended.clone());
            drop(flight);
            // A handler that stopped waiting is no failure.
            let _ = answer.send(ended);
        });
        *registered = Some(worker);
        Ok(outcome)
    }

    /// Wait until `deadline` for the last run's worker; whether it ended.
    pub(crate) async fn join(&self, deadline: Instant) -> bool {
        let Some(mut worker) = held(&self.worker).take() else {
            return true;
        };
        match tokio::time::timeout_at(deadline, &mut worker).await {
            Ok(result) => result.is_ok(),
            Err(_) => {
                held(&self.worker).get_or_insert(worker);
                false
            },
        }
    }

    async fn work(&self, command: Command, generation: i64) -> Outcome {
        match command {
            Command::Certify { report_hash } => self.certify(&report_hash, generation).await,
            Command::Resume(cutover_id) => self.resume(cutover_id, generation).await,
            Command::Abandon(cutover_id) => self.abandon(cutover_id).await,
        }
    }

    /// tx1 at the approved hash over fresh venue evidence, tx2, completion.
    async fn certify(&self, report_hash: &str, generation: i64) -> Outcome {
        let venue = self.evidence.venue().await;
        let input = Tx1Input {
            accounting: &self.accounting,
            epoch: self.epoch,
            symbol: &self.symbol,
            venue: &venue,
            runtime: self.runtime(),
            approved_hash: report_hash,
            gate_generation: generation,
        };
        let run = match tx1(&self.pool, input).await {
            Ok(run) => run,
            Err(Tx1Refusal::Uncertain(cutover_id)) => {
                return self.uncertain(cutover_id, None).await
            },
            Err(refusal @ Tx1Refusal::ReportChanged) => {
                let fresh = self.report(Some(&venue)).await.ok();
                let fresh = fresh.and_then(|(report, _)| serde_json::to_value(report).ok());
                return Outcome::refused("report_changed", refusal.to_string()).with_report(fresh);
            },
            Err(refusal) => {
                let (error, cutover_id) = tx1_error(&refusal);
                return Outcome::refused(error, refusal.to_string()).of_run(cutover_id);
            },
        };
        match tx2::continue_run(self.ctx(), run.cutover_id).await {
            Ok(done) => self.complete(done, generation).await,
            Err(refusal) => self.after_tx2(refusal, run.cutover_id).await,
        }
    }

    /// The named pending run revalidated over fresh evidence and acted on at
    /// its stage, then completion.
    async fn resume(&self, cutover_id: Uuid, generation: i64) -> Outcome {
        let venue = self.evidence.venue().await;
        let input = ResumeInput {
            epoch: self.epoch,
            symbol: &self.symbol,
            venue: &venue,
            runtime: self.runtime(),
            gate_generation: generation,
        };
        match tx2::resume(self.ctx(), input, Some(cutover_id)).await {
            Ok(done) => self.complete(done, generation).await,
            Err(refusal) => self.after_tx2(refusal, cutover_id).await,
        }
    }

    /// O1, O2 and the exclusive completion of the run tx2 left at `tx2`.
    async fn complete(&self, tx2: Tx2Done, generation: i64) -> Outcome {
        let input = CompletionInput {
            epoch: self.epoch,
            symbol: &self.symbol,
            gate_generation: generation,
        };
        let venue = Observing(&*self.evidence);
        match completion::complete(self.ctx(), input, tx2, &venue).await {
            Ok(done) => self.completed(done.cutover_id, Some(done.version)),
            Err(CompletionRefusal::Uncertain(cutover_id)) => {
                self.uncertain(cutover_id, tx2.version.checked_add(1)).await
            },
            Err(CompletionRefusal::Run(refusal)) => self.after_tx2(refusal, tx2.cutover_id).await,
        }
    }

    /// The operator's abandonment of the venue's pending run, which must be
    /// the one named.
    async fn abandon(&self, cutover_id: Uuid) -> Outcome {
        let tenant = self.accounting.tenant_id;
        let pending = tx2::read_pending(&self.pool, tenant, self.venue_id());
        let pending = match tokio::time::timeout(READ_BOUND, pending).await {
            Ok(Ok(pending)) => pending,
            Ok(Err(error)) => return Outcome::refused("unavailable", error.to_string()),
            Err(_) => {
                return Outcome::refused("timeout", "the pending run's read exceeded its bound")
            },
        };
        match pending {
            None => Outcome::refused("no_pending_run", "the venue has no pending run"),
            Some(run) if run.cutover_id != cutover_id => {
                Outcome::refused("other_run", "the venue's pending run is not the one named")
                    .of_run(Some(run.cutover_id))
            },
            Some(_) => match tx2::abandon(&self.pool, cutover_id, AbandonReason::Operator).await {
                Ok(true) => Outcome::Abandoned {
                    cutover_id,
                    abandon_reason: AbandonReason::Operator.as_str(),
                },
                Ok(false) => Outcome::refused("run_ended", "the run is no longer pending")
                    .of_run(Some(cutover_id)),
                Err(refusal) => self.after_tx2(refusal, cutover_id).await,
            },
        }
    }

    /// A tx2, resume or completion refusal of run `cutover_id`: an unanswered
    /// `COMMIT` is read back; anything else is answered as it is.
    async fn after_tx2(&self, refusal: Tx2Refusal, cutover_id: Uuid) -> Outcome {
        let run = match &refusal {
            Tx2Refusal::Uncertain(_) => return self.uncertain(cutover_id, None).await,
            Tx2Refusal::OtherRun(other) => Some(*other),
            Tx2Refusal::NoPendingRun => None,
            _ => Some(cutover_id),
        };
        let abandon_reason = match &refusal {
            Tx2Refusal::Abandoned(reason) => Some(reason.as_str()),
            _ => None,
        };
        Outcome::refused(tx2_error(&refusal), refusal.to_string())
            .of_run(run)
            .because(abandon_reason)
    }

    /// The exact state of run `cutover_id` after an unanswered `COMMIT`. A
    /// complete run is complete whoever saw its answer; `version` is its
    /// v₁ + 3 when the caller knows it.
    async fn uncertain(&self, cutover_id: Uuid, version: Option<i64>) -> Outcome {
        let tenant = self.accounting.tenant_id;
        let status = completion::status(&self.pool, tenant, self.venue_id(), cutover_id).await;
        let (state, abandon_reason) = match status {
            Ok(RunStatus::Complete) => return self.completed(cutover_id, version),
            Ok(RunStatus::Absent) => ("absent", None),
            Ok(RunStatus::Pending) => ("pending", None),
            Ok(RunStatus::Abandoned(reason)) => ("abandoned", Some(reason)),
            Err(error) => {
                tracing::warn!(%cutover_id, %error, "cutover run's state unreadable after an unanswered COMMIT");
                ("unknown", None)
            },
        };
        Outcome::Uncertain { cutover_id, state, abandon_reason }
    }

    /// A complete run: the clean stop asked for, the gate untouched.
    fn completed(&self, cutover_id: Uuid, version: Option<i64>) -> Outcome {
        tracing::info!(
            %cutover_id,
            ?version,
            "cutover certificate complete; stopping cleanly to restart in ordinary mode"
        );
        self.stop.ask_by(Instant::now(), STOP_CAUSE);
        Outcome::Complete { cutover_id, version }
    }
}

/// tx1's refusal's error and the run it names.
fn tx1_error(refusal: &Tx1Refusal) -> (&'static str, Option<Uuid>) {
    use Tx1Refusal as R;
    match refusal {
        R::BudgetModel(_) => ("budget_model", None),
        R::NoAccountingRow => ("no_accounting_row", None),
        R::Pending(run) => ("pending", *run),
        R::Certified(run) => ("certified", *run),
        R::UnreadableRun(_) => ("unreadable_run", None),
        R::CheckFailed(_) => ("check_failed", None),
        R::ReportChanged => ("report_changed", None),
        R::Undecided => ("undecided", None),
        R::Ledger(_) => ("accounting_row", None),
        R::Database(_) => ("unavailable", None),
        R::Timeout => ("timeout", None),
        R::Uncertain(run) => ("uncertain", Some(*run)),
    }
}

fn tx2_error(refusal: &Tx2Refusal) -> &'static str {
    use Tx2Refusal as R;
    match refusal {
        R::NoPendingRun => "no_pending_run",
        R::OtherRun(_) => "other_run",
        R::RunEnded(_) => "run_ended",
        R::UnreadableRun(_) => "unreadable_run",
        R::Moved(_) => "version_moved",
        R::Suspended(_) => "suspended",
        R::CertificateInProgress => "certificate_in_progress",
        R::UnknownAppend(_) => "unknown_append",
        R::Append(_) => "append_failed",
        R::ApplyFailed(_) => "apply_failed",
        R::Accounting(_) => "accounting",
        R::Abandoned(_) => "abandoned",
        R::AbandonFailed(..) => "abandon_failed",
        R::Database(_) => "unavailable",
        R::Timeout(_) => "timeout",
        R::Uncertain(_) => "uncertain",
    }
}
