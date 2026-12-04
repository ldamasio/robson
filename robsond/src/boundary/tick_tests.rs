//! C-3a §1.5 without a database: the composition's refusals and its roots.
//! A clock before B + 60 s or not valid sends no request and runs no
//! statement; the kline is one HTTP submission (2) under `boundary_mark`,
//! nested once under `boundary_completion`; a clock found invalid at its
//! second extraction, immediately before the transaction, refuses `Clock`
//! with no statement (T9 (c)). The fixture reads here serve the daemon's
//! ordinary-tick tests too, at a fixed instant.
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
};

use chrono::{TimeDelta, TimeZone as _};
use robson_exec::{
    order_journal::OrderJournal,
    venue::{AccountKind, VenueId},
    venue_ledger::ClockVerdict,
};
use tracing::instrument::WithSubscriber as _;
use uuid::Uuid;

use super::*;
use crate::{balance_accounting::GenerationCell, operation_observation::probe::Probe};

/// Boundary reads at a fixed instant: every extraction gives `at` with the
/// next queued verdict (valid once the queue is empty) on `sample`; the
/// kline answers B's minute at `close`. Counts the reservations and sends.
pub(crate) struct FixtureReads {
    pub(crate) sample: Uuid,
    pub(crate) at: Mutex<DateTime<Utc>>,
    pub(crate) verdicts: Mutex<VecDeque<ClockVerdict>>,
    pub(crate) close: Mutex<String>,
    pub(crate) reserved: AtomicUsize,
    pub(crate) sent: Arc<AtomicUsize>,
}

impl FixtureReads {
    pub(crate) fn new(sample: Uuid, at: DateTime<Utc>) -> Self {
        Self {
            sample,
            at: Mutex::new(at),
            verdicts: Mutex::default(),
            close: Mutex::new("97000.5".to_string()),
            reserved: AtomicUsize::new(0),
            sent: Arc::default(),
        }
    }

    pub(crate) fn set_at(&self, at: DateTime<Utc>) {
        *self.at.lock().unwrap() = at;
    }

    pub(crate) fn sent(&self) -> usize {
        self.sent.load(Ordering::SeqCst)
    }
}

impl MarkVenue for FixtureReads {
    type Reserved = ();

    fn try_reserve(&self, _weight: u32) -> Result<(), Failure> {
        self.reserved.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn read_kline(
        &self,
        _reserved: (),
        start_ms: u64,
    ) -> impl Future<Output = Result<(u16, String), Failure>> + Send {
        let close = self.close.lock().unwrap().clone();
        let sent = Arc::clone(&self.sent);
        async move {
            sent.fetch_add(1, Ordering::SeqCst);
            let open = i64::try_from(start_ms)?;
            let rows = serde_json::json!([[open, "0", "0", "0", close, "0", open + 59_999]]);
            Ok((200, rows.to_string()))
        }
    }
}

impl BoundaryReads for FixtureReads {
    fn boundary_clock(&self) -> Result<BoundaryClock, Failure> {
        let verdict = self.verdicts.lock().unwrap().pop_front().unwrap_or(ClockVerdict::Valid);
        Ok(BoundaryClock {
            at: *self.at.lock().unwrap(),
            evidence: ClockEvidence {
                sample_id: self.sample,
                wall_delta_ms: 4,
                mono_delta_ms: 5,
                verdict,
            },
        })
    }
}

fn january() -> NaiveDate {
    NaiveDate::from_ymd_opt(2027, 1, 1).unwrap()
}

fn at(seconds: i64) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).single().unwrap() + TimeDelta::seconds(seconds)
}

const ASSETS: &[CommissionAssets<'static>] = &[CommissionAssets {
    symbol: "BTCUSDT",
    base: "BTC",
    quote: "USDT",
}];

fn accounting() -> BalanceAccounting {
    let venue = VenueId::new(VenueId::BINANCE_SPOT);
    let cell = GenerationCell::default();
    BalanceAccounting::for_daemon(AccountKind::BalanceAccount, Uuid::now_v7(), &venue, &cell)
        .expect("a balance account")
}

/// One composition on a pool that is never connected: its result and every
/// job root it opened.
async fn compose(
    reads: &FixtureReads,
) -> (
    Result<Written, Failure>,
    Vec<crate::operation_observation::probe::JobObservation>,
) {
    let probe = Probe::new();
    let pool = crate::capability::worker_venue::disconnected_pool();
    let journal = OrderJournal::unpersisted();
    let accounting = accounting();
    let completed = complete_current(&pool, &accounting, journal.gate(), reads, january(), ASSETS)
        .with_subscriber(probe.dispatch())
        .await;
    let jobs = probe.take_jobs();
    probe.release();
    (completed, jobs)
}

/// Before B + 60 s, or on a clock that is not valid, the composition refuses
/// at once: no reservation, no request, no statement; its root scores 0.
#[tokio::test]
async fn an_early_or_invalid_clock_sends_nothing() {
    for (seconds, verdict) in [(59, ClockVerdict::Valid), (90, ClockVerdict::Invalid)] {
        let reads = FixtureReads::new(Uuid::now_v7(), at(seconds));
        reads.verdicts.lock().unwrap().push_back(verdict);
        let (completed, jobs) = compose(&reads).await;
        let refused =
            completed.expect_err("refused").downcast::<crate::boundary::context::Refusal>();
        assert!(
            matches!(refused.as_deref(), Ok(crate::boundary::context::Refusal::Clock)),
            "{refused:?}"
        );
        assert_eq!((reads.reserved.load(Ordering::SeqCst), reads.sent()), (0, 0));
        assert_eq!(jobs, [("boundary_completion", [0, 0, 0, 0], 0, false, false, 2)]);
    }
}

/// T9 (c): a clock still valid at the gate but found invalid at its
/// extraction immediately before the transaction: the mark was read (one
/// HTTP submission, 2, under its own root), and completion refuses `Clock`
/// before any statement; the completion root scores only its nested mark.
#[tokio::test]
async fn a_clock_invalid_before_the_transaction_refuses_with_no_statement() {
    let reads = FixtureReads::new(Uuid::now_v7(), at(90));
    reads
        .verdicts
        .lock()
        .unwrap()
        .extend([ClockVerdict::Valid, ClockVerdict::Invalid]);
    let (completed, jobs) = compose(&reads).await;
    let refused = completed.expect_err("refused").downcast::<completion::Refusal>();
    assert!(matches!(refused.as_deref(), Ok(completion::Refusal::Clock)), "{refused:?}");
    assert_eq!((reads.reserved.load(Ordering::SeqCst), reads.sent()), (1, 1));
    assert_eq!(jobs, [
        ("boundary_completion", [0, 0, 0, 0], 1, false, false, 2),
        ("boundary_mark", [0, 0, 0, 0], 2, false, false, 1),
    ]);
}

/// The kline the venue answers for another minute is no mark: the mark root
/// still counts its one submission, and nothing else runs.
#[tokio::test]
async fn a_refused_kline_is_one_submission_and_no_statement() {
    let reads = FixtureReads::new(Uuid::now_v7(), at(90));
    *reads.close.lock().unwrap() = "0".to_string();
    let (completed, jobs) = compose(&reads).await;
    assert!(completed.is_err());
    assert_eq!(reads.sent(), 1);
    assert_eq!(jobs, [
        ("boundary_completion", [0, 0, 0, 0], 1, false, false, 2),
        ("boundary_mark", [0, 0, 0, 0], 2, false, false, 2),
    ]);
}
