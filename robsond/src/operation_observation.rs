//! Fixed-size whole-scan observations. Query attempts are not wire
//! acknowledgements.
//!
//! Counted operation roots: `reconciliation_work` (its own metrics, as they
//! always were) and, for every other job, [`job`]'s root (8p-O), labelled by
//! the job's name in `robsond_operation_*`. Each `operation_io` attempt counts
//! once, under its nearest root.
use std::{
    future::Future,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, LazyLock,
    },
};

use prometheus::{
    register_histogram, register_histogram_vec, register_int_counter, register_int_counter_vec,
    register_int_gauge, Histogram, HistogramVec, IntCounter, IntCounterVec, IntGauge,
};
use tracing::{
    field::{Field, Visit},
    span::{Attributes, Id, Record},
    Instrument as _, Subscriber,
};
use tracing_subscriber::{
    layer::{Context, Layer},
    registry::LookupSpan,
};

const REVIEW_THRESHOLD: u64 = 15;
const ENDPOINTS: [&str; 10] = [
    "inventory",
    "conditional",
    "order",
    "open_orders",
    "trades",
    "wallet",
    "price",
    "rules",
    "klines",
    "other",
];

/// A counted job: one root per job, alerted above the same threshold (8p-O).
/// A job root counts the attempts it reaches but a nested root's, and each
/// job operation nested in it as one: a job whose proven count exceeds 15
/// splits its operations (8p PLAN-r3 §7.2's), and a loop of them still shows
/// in its parent's score.
#[derive(Clone, Copy, Debug)]
pub enum Job {
    /// A balance account's boundary poll (partitions, pending rows, the
    /// month's view: 9 statements; with the zero reset and its apply, 11) and
    /// its startup's pending rows.
    BoundaryTick,
    /// 8p-2's zero reset append: 8 statements, 4 refused, 7 deduplicated.
    BoundaryZeroReset,
    /// A month reset's fetch and apply: 7 statements, 6 without a generation.
    BoundaryApply,
    /// 8p-6's first reset append over a complete revision: 13 statements, 12
    /// without a generation; a refusal rolls back after 7 (the guard's) or 8
    /// (`E(B)`'s), one fewer each without a generation.
    BoundaryFirstReset,
    /// A balance account's capital observation (ADR-0056 step 8l-8c1): one
    /// balance snapshot, 10 statements (the ledger's leg symbols, then the
    /// snapshot's nine), whatever the legs.
    CapitalObservation,
    /// 8p-6's boundary recalibration append over a complete revision past
    /// the month's publication (8p PLAN-r3 §6.6).
    BoundaryRecal,
    /// 8p-6's guarded recalibration apply with its receipt.
    BoundaryRecalApply,
    /// C-3a §1.5: the boundary mark's one kline submission (HTTP, 2).
    BoundaryMark,
    /// C-3a §1.5: month K's completion in an ordinary tick: the nested mark
    /// and the completion transaction (12 statements without a generation
    /// or a carried leg; 13 scored).
    BoundaryCompletion,
    /// C-3a §1.4: an ordinary tick's whole publication step: its view, the
    /// nested append and apply, and a lost-ACK confirmation view.
    BoundaryPublication,
}
/// The [`Job`]s' `operation` labels, in its order.
const JOBS: [&str; 10] = [
    "boundary_tick",
    "boundary_zero_reset",
    "boundary_apply",
    "boundary_first_reset",
    "capital_observation",
    "boundary_recal",
    "boundary_recal_apply",
    "boundary_mark",
    "boundary_completion",
    "boundary_publication",
];
/// A job's observed operations and their summed work (count, sum), for the
/// measured statement budgets of other modules' tests (C-3 §3).
#[cfg(test)]
pub(crate) fn job_work_for_test(job: Job) -> (u64, u64) {
    let work = JOB_WORK.with_label_values(&[JOBS[job as usize]]);
    (work.get_sample_count(), work.get_sample_sum() as u64)
}
/// Serializes the tests that run job roots, so each reads its own global
/// deltas exactly.
#[cfg(test)]
pub(crate) static JOB_METRICS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone, Copy)]
#[repr(u64)]
enum IoKind {
    Query          = 1,
    Begin          = 2,
    Commit         = 3,
    RollbackQueued = 4,
    Http           = 5,
    Local          = 6,
    Incomplete     = 7,
}
impl IoKind {
    fn from_code(value: u64) -> Option<Self> {
        match value {
            1 => Some(Self::Query),
            2 => Some(Self::Begin),
            3 => Some(Self::Commit),
            4 => Some(Self::RollbackQueued),
            5 => Some(Self::Http),
            6 => Some(Self::Local),
            7 => Some(Self::Incomplete),
            _ => None,
        }
    }
}
static OVER: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "robsond_reconciliation_work_over_threshold_total",
        "Scans crossing DB attempts plus twice HTTP submissions > 15"
    )
    .unwrap()
});
static INCOMPLETE: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "robsond_reconciliation_work_incomplete_total",
        "Scans with incomplete attribution or saturated counters"
    )
    .unwrap()
});
static PENDING: LazyLock<IntGauge> = LazyLock::new(|| {
    register_int_gauge!(
        "robsond_reconciliation_work_pending",
        "Observations retained by foreground or existing pending work"
    )
    .unwrap()
});
static WORK: LazyLock<Histogram> = LazyLock::new(|| {
    register_histogram!(
        "robsond_reconciliation_work",
        "Observed scan work including late work; incomplete observations are explicitly counted",
        vec![0., 1., 2., 4., 8., 15., 16., 24., 32., 64., 128., 256., 1024.]
    )
    .unwrap()
});
static DB: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "robsond_reconciliation_db_attempts_total",
        "Reached public SQLx query and transaction attempts"
    )
    .unwrap()
});
static HTTP: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "robsond_reconciliation_http_submissions_total",
        "Real single-shot HTTP submissions; not venue receipt proof"
    )
    .unwrap()
});
static LOCAL: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "robsond_reconciliation_local_calls_total",
        "Reached local repository operations, excluded from network score"
    )
    .unwrap()
});
static JOB_OVER: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "robsond_operation_over_threshold_total",
        "Job operations crossing DB attempts, twice HTTP submissions and nested job operations > 15",
        &["operation"]
    )
    .unwrap()
});
static JOB_INCOMPLETE: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "robsond_operation_incomplete_total",
        "Job operations with incomplete attribution or saturated counters",
        &["operation"]
    )
    .unwrap()
});
static JOB_WORK: LazyLock<HistogramVec> = LazyLock::new(|| {
    register_histogram_vec!(
        "robsond_operation_work",
        "Work per job operation: DB attempts, twice HTTP submissions and nested job operations",
        &["operation"],
        vec![0., 1., 2., 4., 8., 15., 16., 24., 32., 64., 128., 256., 1024.]
    )
    .unwrap()
});
static JOB_OUTCOMES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "robsond_operation_observations_total",
        "Final observed outcome of each job operation",
        &["operation", "outcome"]
    )
    .unwrap()
});

#[derive(Default)]
struct Counts {
    #[cfg(test)]
    db_kinds: [AtomicU64; 4],
    db: AtomicU64,
    http: AtomicU64,
    local: AtomicU64,
    score: AtomicU64,
    over: AtomicBool,
    incomplete: AtomicBool,
    outcome: AtomicU64,
    /// `None` for `reconciliation_work`; a job root's index in [`JOBS`].
    job: Option<usize>,
}
impl Counts {
    fn incomplete(&self) {
        if !self.incomplete.swap(true, Ordering::Relaxed) {
            match self.job {
                None => INCOMPLETE.inc(),
                Some(job) => JOB_INCOMPLETE.with_label_values(&[JOBS[job]]).inc(),
            }
        }
    }
    /// A reconciliation scan's global attempt counter; a job has none.
    fn reconciliation(&self, counter: &IntCounter) {
        if self.job.is_none() {
            counter.inc();
        }
    }
    fn add(&self, counter: &AtomicU64, amount: u64) -> u64 {
        let old = counter
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| Some(n.saturating_add(amount)))
            .unwrap_or_else(|n| n);
        if old.checked_add(amount).is_none() {
            self.incomplete();
        }
        old.saturating_add(amount)
    }
    fn attempt(&self, kind: u64, endpoint: Option<u64>) {
        #[cfg(test)]
        if (1..=4).contains(&kind) {
            self.db_kinds[(kind - 1) as usize].fetch_add(1, Ordering::Relaxed);
        }
        let weight = match IoKind::from_code(kind) {
            Some(IoKind::Query | IoKind::Begin | IoKind::Commit | IoKind::RollbackQueued) => {
                self.add(&self.db, 1);
                self.reconciliation(&DB);
                1
            },
            Some(IoKind::Http) => {
                self.add(&self.http, 1);
                self.reconciliation(&HTTP);
                let index = endpoint.and_then(|v| usize::try_from(v).ok()).filter(|v| *v < 9);
                if index.is_none() {
                    self.incomplete();
                }
                self.reconciliation(
                    &HTTP_ENDPOINT.with_label_values(&[ENDPOINTS[index.unwrap_or(9)]]),
                );
                2
            },
            Some(IoKind::Local) => {
                self.add(&self.local, 1);
                self.reconciliation(&LOCAL);
                0
            },
            Some(IoKind::Incomplete) => {
                self.incomplete();
                0
            },
            _ => {
                self.incomplete();
                0
            },
        };
        self.score(weight);
    }
    /// Add `weight` to the score, alerting once when it crosses the threshold.
    fn score(&self, weight: u64) {
        let score = self.add(&self.score, weight);
        if score > REVIEW_THRESHOLD && !self.over.swap(true, Ordering::Relaxed) {
            if let Some(job) = self.job {
                JOB_OVER.with_label_values(&[JOBS[job]]).inc();
                tracing::warn!(target: "robsond::operation_summary", operation = JOBS[job], score, threshold = REVIEW_THRESHOLD, "Operation work requires cardinality review and optimization");
                return;
            }
            OVER.inc();
            tracing::warn!(target: "robsond::operation_summary", score, threshold = REVIEW_THRESHOLD, "Reconciliation work requires cardinality review and optimization");
        }
    }
}
struct Root(Arc<Counts>);
struct Attempt {
    owner: Arc<Counts>,
    kind: u64,
    endpoint: Option<u64>,
    reached: AtomicBool,
}
#[derive(Default)]
struct Fields {
    kind: Option<u64>,
    endpoint: Option<u64>,
    outcome: Option<u64>,
    operation: Option<u64>,
}
impl Visit for Fields {
    fn record_u64(&mut self, field: &Field, value: u64) {
        match field.name() {
            "io_kind" => self.kind = Some(value),
            "io_endpoint" => self.endpoint = Some(value),
            "outcome" => self.outcome = Some(value),
            "operation" => self.operation = Some(value),
            _ => {},
        }
    }
    fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
}
static HTTP_ENDPOINT: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "robsond_reconciliation_http_endpoint_total",
        "Real submissions by fixed path class; exchange guardrail weight is two",
        &["endpoint"]
    )
    .unwrap()
});
static OUTCOMES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "robsond_reconciliation_observations_total",
        "Final observed outcome; does not establish financial acceptance",
        &["outcome"]
    )
    .unwrap()
});
/// Materialize zero counters before a first crossing, independently of logs.
pub fn initialize_metrics() {
    LazyLock::force(&OVER);
    LazyLock::force(&INCOMPLETE);
    LazyLock::force(&PENDING);
    LazyLock::force(&WORK);
    LazyLock::force(&DB);
    LazyLock::force(&HTTP);
    LazyLock::force(&LOCAL);
    for endpoint in ENDPOINTS {
        HTTP_ENDPOINT.with_label_values(&[endpoint]);
    }
    for outcome in ["success", "error", "cancelled"] {
        OUTCOMES.with_label_values(&[outcome]);
    }
    for job in JOBS {
        JOB_OVER.with_label_values(&[job]);
        JOB_INCOMPLETE.with_label_values(&[job]);
        JOB_WORK.with_label_values(&[job]);
        for outcome in ["success", "error", "cancelled"] {
            JOB_OUTCOMES.with_label_values(&[job, outcome]);
        }
    }
}
/// Count `work` as one operation of `job`: each `operation_io` attempt it
/// reaches (a nested root's excepted), alerted above 15, and its outcome from
/// its result; dropped unfinished, it is cancelled and incomplete. Adopting a
/// root is `job(Job::X, work).await` around the job's existing future.
pub async fn job<T, E>(job: Job, work: impl Future<Output = Result<T, E>>) -> Result<T, E> {
    let root = tracing::info_span!(target: "robson_operation", "operation_work", operation = job as u64, outcome = tracing::field::Empty);
    let result = work.instrument(root.clone()).await;
    root.record("outcome", if result.is_ok() { 1_u64 } else { 2_u64 });
    result
}
/// Independent of the text log filter. No SQL/URL/identifier fields are
/// visited.
pub struct OperationLayer;
/// Only observation callsites enable this layer; unrelated debug/SQL logging
/// keeps its existing text-filter decision and does not become globally
/// enabled.
pub fn layer<S>() -> impl Layer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    OperationLayer.with_filter(tracing_subscriber::filter::filter_fn(|metadata| {
        metadata.target() == "robson_operation"
    }))
}
impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for OperationLayer {
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else {
            return;
        };
        if attrs.metadata().target() != "robson_operation" {
            return;
        }
        if attrs.metadata().name() == "reconciliation_work" {
            PENDING.inc();
            span.extensions_mut().insert(Root(Arc::new(Counts::default())));
            return;
        }
        let mut fields = Fields::default();
        attrs.record(&mut fields);
        if attrs.metadata().name() == "operation_work" {
            let job = fields.operation.and_then(|job| usize::try_from(job).ok());
            if let Some(job) = job.filter(|job| *job < JOBS.len()) {
                // One unit of its parent job's work, whatever its own count.
                let parent = span.scope().skip(1).find_map(|parent| {
                    parent.extensions().get::<Root>().map(|root| Arc::clone(&root.0))
                });
                if let Some(parent) = parent.filter(|parent| parent.job.is_some()) {
                    parent.score(1);
                }
                let counts = Counts { job: Some(job), ..Counts::default() };
                span.extensions_mut().insert(Root(Arc::new(counts)));
            }
            return;
        }
        let Some(kind) = fields.kind else {
            return;
        };
        let owner = span
            .scope()
            .skip(1)
            .find_map(|parent| parent.extensions().get::<Root>().map(|root| Arc::clone(&root.0)));
        if let Some(owner) = owner {
            span.extensions_mut().insert(Attempt {
                owner,
                kind,
                endpoint: fields.endpoint,
                reached: AtomicBool::new(false),
            });
        }
    }
    fn on_enter(&self, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else {
            return;
        };
        let extensions = span.extensions();
        if let Some(attempt) = extensions.get::<Attempt>() {
            if !attempt.reached.swap(true, Ordering::Relaxed) {
                attempt.owner.attempt(attempt.kind, attempt.endpoint);
            }
        }
    }
    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else {
            return;
        };
        let mut fields = Fields::default();
        values.record(&mut fields);
        let extensions = span.extensions();
        if let (Some(root), Some(outcome)) = (extensions.get::<Root>(), fields.outcome) {
            root.0.outcome.store(outcome, Ordering::Relaxed);
        }
    }
    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(&id) else {
            return;
        };
        let extensions = span.extensions();
        if let Some(root) = extensions.get::<Root>() {
            let counts = &root.0;
            if counts.outcome.load(Ordering::Relaxed) == 0 {
                counts.incomplete();
            }
            let outcome = match counts.outcome.load(Ordering::Relaxed) {
                1 => "success",
                2 => "error",
                _ => "cancelled",
            };
            // Prometheus requires f64; this is a non-financial integer work count.
            #[allow(clippy::disallowed_types)]
            let work_count_for_histogram = counts.score.load(Ordering::Relaxed) as f64;
            if let Some(job) = counts.job {
                JOB_OUTCOMES.with_label_values(&[JOBS[job], outcome]).inc();
                JOB_WORK.with_label_values(&[JOBS[job]]).observe(work_count_for_histogram);
                tracing::info!(target: "robsond::operation_summary", operation = JOBS[job], db_attempts = counts.db.load(Ordering::Relaxed), http_submissions = counts.http.load(Ordering::Relaxed), incomplete = counts.incomplete.load(Ordering::Relaxed), outcome, "Operation observation ended");
                return;
            }
            OUTCOMES.with_label_values(&[outcome]).inc();
            WORK.observe(work_count_for_histogram);
            PENDING.dec();
            tracing::info!(target: "robsond::operation_summary", db_attempts = counts.db.load(Ordering::Relaxed), http_submissions = counts.http.load(Ordering::Relaxed), local_calls = counts.local.load(Ordering::Relaxed), incomplete = counts.incomplete.load(Ordering::Relaxed), outcome = counts.outcome.load(Ordering::Relaxed), "Reconciliation observation ended after its retained work");
        }
    }
}

#[cfg(all(test, any(feature = "postgres", feature = "crash-points")))]
pub(crate) mod probe {
    use std::sync::Mutex;

    use tracing_subscriber::prelude::*;

    use super::*;
    type Latest = Arc<Mutex<Option<Arc<Counts>>>>;
    type Jobs = Arc<Mutex<Vec<Arc<Counts>>>>;
    type Events = Arc<Mutex<Vec<(&'static str, u64)>>>;
    /// A job root as [`Probe::take_jobs`] reports it.
    pub(crate) type JobObservation = (&'static str, [u64; 4], u64, bool, bool, u64);
    /// The latest reconciliation root, every job root, and each attempt a job
    /// root owns, in the order of their first enter (8p-O).
    #[derive(Clone)]
    struct Capture(Latest, Jobs, Events);
    /// An attempt whose first enter is logged.
    struct Logged;
    impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for Capture {
        fn on_new_span(&self, _: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
            if let Some(span) = ctx.span(id) {
                if let Some(root) = span.extensions().get::<Root>() {
                    match root.0.job {
                        None => *self.0.lock().unwrap() = Some(Arc::clone(&root.0)),
                        Some(_) => self.1.lock().unwrap().push(Arc::clone(&root.0)),
                    }
                }
            }
        }
        fn on_enter(&self, id: &Id, ctx: Context<'_, S>) {
            let Some(span) = ctx.span(id) else {
                return;
            };
            let event = {
                let extensions = span.extensions();
                match (extensions.get::<Attempt>(), extensions.get::<Logged>()) {
                    (Some(attempt), None) => attempt.owner.job.map(|job| (JOBS[job], attempt.kind)),
                    _ => None,
                }
            };
            if let Some(event) = event {
                span.extensions_mut().insert(Logged);
                self.2.lock().unwrap().push(event);
            }
        }
    }
    pub(crate) struct Probe {
        dispatch: tracing::Dispatch,
        // Retain a second registered dispatcher until after the real one drops.
        // It is never installed as a default and enables no callsite.
        _registration_guard: tracing::Dispatch,
        latest: Latest,
        jobs: Jobs,
        events: Events,
    }
    impl Probe {
        pub(crate) fn new() -> Self {
            let latest = Arc::new(Mutex::new(None));
            let jobs = Jobs::default();
            let events = Events::default();
            // tracing-core 0.1.36's JustOne callsite path asks the registering
            // thread's default. An unobserved peer can otherwise cache NEVER
            // while this local probe is the only registered dispatcher.
            let registration_guard =
                tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
            let capture = Capture(Arc::clone(&latest), Arc::clone(&jobs), Arc::clone(&events));
            let subscriber = tracing_subscriber::registry().with(layer()).with(capture);
            Self {
                dispatch: tracing::Dispatch::new(subscriber),
                _registration_guard: registration_guard,
                latest,
                jobs,
                events,
            }
        }
        /// Each attempt a job root owned since the last call, in the order of
        /// its first enter: the owner's label and the attempt's `io_kind`.
        pub(crate) fn take_events(&self) -> Vec<(&'static str, u64)> {
            std::mem::take(&mut *self.events.lock().unwrap())
        }
        /// Each job root observed since the last call, in creation order: its
        /// label, its DB attempts by kind (statement, `BEGIN`, `COMMIT`,
        /// `ROLLBACK`), its score (those plus one per nested job operation),
        /// whether it crossed 15, whether it is incomplete, and its outcome
        /// (1 success, 2 error, 0 none yet).
        pub(crate) fn take_jobs(&self) -> Vec<JobObservation> {
            let jobs = std::mem::take(&mut *self.jobs.lock().unwrap());
            jobs.iter()
                .map(|c| {
                    let kinds = c.db_kinds.each_ref().map(|k| k.load(Ordering::Relaxed));
                    assert_eq!(c.db.load(Ordering::Relaxed), kinds.iter().sum::<u64>());
                    (
                        JOBS[c.job.unwrap()],
                        kinds,
                        c.score.load(Ordering::Relaxed),
                        c.over.load(Ordering::Relaxed),
                        c.incomplete.load(Ordering::Relaxed),
                        c.outcome.load(Ordering::Relaxed),
                    )
                })
                .collect()
        }
        pub(crate) fn dispatch(&self) -> tracing::Dispatch {
            self.dispatch.clone()
        }
        /// Drop the probe after first releasing its captured Counts. A peer
        /// test thread rebuilding callsite interest can briefly upgrade the
        /// globally registered (weak) dispatcher, keeping this subscriber and
        /// its Capture alive for an instant after the probe drops; clearing
        /// the capture first means it no longer holds the observed origin, so
        /// strong-count ownership checks see only the test's own reference.
        pub(crate) fn release(self) {
            self.latest.lock().unwrap().take();
            self.jobs.lock().unwrap().clear();
            self.events.lock().unwrap().clear();
        }
        pub(crate) fn snapshot(&self) -> [u64; 9] {
            let guard = self.latest.lock().unwrap();
            let c = guard.as_ref().expect("real observation root");
            [
                c.db.load(Ordering::Relaxed),
                c.http.load(Ordering::Relaxed),
                c.local.load(Ordering::Relaxed),
                c.score.load(Ordering::Relaxed),
                u64::from(c.incomplete.load(Ordering::Relaxed)),
                c.db_kinds[0].load(Ordering::Relaxed),
                c.db_kinds[1].load(Ordering::Relaxed),
                c.db_kinds[2].load(Ordering::Relaxed),
                c.db_kinds[3].load(Ordering::Relaxed),
            ]
        }
    }

    #[cfg(test)]
    mod tests {
        use tracing::{instrument::WithSubscriber, Instrument};

        use super::*;

        // One new callsite, shared by the unobserved first touch and the real
        // polled future. No SQL is executed or replayed by this regression.
        fn boundary() -> tracing::Span {
            tracing::info_span!(target: "robson_operation", "operation_io", io_kind = 1_u64)
        }

        #[tokio::test]
        async fn callsite_first_registered_without_subscriber_is_counted_when_polled() {
            let probe = Probe::new();
            std::thread::spawn(|| {
                tracing::dispatcher::get_default(|dispatch| {
                    assert!(dispatch.is::<tracing::subscriber::NoSubscriber>());
                });
                assert!(boundary().is_disabled(), "first touch has no subscriber");
            })
            .join()
            .expect("unobserved registration thread joined");

            let polled = AtomicU64::new(0);
            robson_exec::observation::reconciliation(async {
                async {
                    polled.fetch_add(1, Ordering::Relaxed);
                }
                .instrument(boundary())
                .await;
                tracing::Span::current().record("outcome", 1_u64);
            })
            .with_subscriber(probe.dispatch())
            .await;

            assert_eq!(polled.load(Ordering::Relaxed), 1, "real future body polled once");
            assert_eq!(
                probe.snapshot(),
                [1, 0, 0, 1, 0, 1, 0, 0, 0],
                "the one reached boundary remains observed after an unobserved first registration"
            );
        }

        /// 8p-O, review round 2: two job roots that swap a statement of one
        /// kind keep their totals by kind and score, but not the ordered owners
        /// of their attempts, which the boundary tests compare with the proxy.
        #[test]
        fn a_compensating_swap_keeps_totals_but_not_owners() {
            let _serial = JOB_METRICS.blocking_lock();
            let run = |swapped: bool| {
                let probe = Probe::new();
                tracing::dispatcher::with_default(&probe.dispatch(), || {
                    let root = |job: Job| {
                        let operation = job as u64;
                        tracing::info_span!(target: "robson_operation", "operation_work", operation, outcome = 1_u64)
                    };
                    let (append, apply) = (root(Job::BoundaryZeroReset), root(Job::BoundaryApply));
                    let wire = [(&append, 1_u64), (&append, 3), (&apply, 1), (&apply, 2)];
                    let owners = if swapped { [2, 1, 0, 3] } else { [0, 1, 2, 3] };
                    for (statement, owner) in wire.iter().zip(owners) {
                        let kind = statement.1;
                        let owner = wire[owner].0;
                        tracing::info_span!(target: "robson_operation", parent: owner, "operation_io", io_kind = kind)
                            .in_scope(|| {});
                    }
                });
                let totals: Vec<_> =
                    probe.take_jobs().into_iter().map(|job| (job.0, job.1, job.2)).collect();
                let events = probe.take_events();
                probe.release();
                (totals, events)
            };
            let (correct, swapped) = (run(false), run(true));
            assert_eq!(correct.0, swapped.0, "the same totals by kind and score");
            let expected: [(&str, u64); 4] = [
                ("boundary_zero_reset", 1),
                ("boundary_zero_reset", 3),
                ("boundary_apply", 1),
                ("boundary_apply", 2),
            ];
            assert_eq!(correct.1, expected);
            assert_ne!(swapped.1, expected, "the swap is visible in the owners");
        }
    }
}

#[cfg(test)]
mod tests {
    include!("operation_observation_heap_tests.rs");
    include!("operation_observation_retry_tests.rs");

    use std::{
        future::{poll_fn, Future},
        task::Poll,
    };

    use tracing::{instrument::WithSubscriber, Instrument};
    use tracing_subscriber::prelude::*;

    use super::*;

    fn current() -> Arc<Counts> {
        tracing::Span::with_subscriber(&tracing::Span::current(), |(id, dispatch)| {
            let registry = dispatch.downcast_ref::<tracing_subscriber::Registry>().unwrap();
            let span = registry.span(id).unwrap();
            span.scope()
                .find_map(|s| s.extensions().get::<Root>().map(|r| Arc::clone(&r.0)))
                .unwrap()
        })
        .unwrap()
    }
    fn io(kind: u64) -> tracing::Span {
        tracing::info_span!(target: "robson_operation", "operation_io", io_kind = kind)
    }
    #[tokio::test]
    async fn pending_repolls_and_cancel_are_one_reached_attempt() {
        async {
            robson_exec::observation::reconciliation(async {
                let counts = current();
                let mut future = Box::pin(std::future::pending::<()>().instrument(io(1)));
                for _ in 0..3 {
                    poll_fn(|cx| {
                        assert!(future.as_mut().poll(cx).is_pending());
                        Poll::Ready(())
                    })
                    .await;
                }
                drop(future);
                assert_eq!(counts.db.load(Ordering::Relaxed), 1, "polls are not queries");
                assert_eq!(counts.score.load(Ordering::Relaxed), 1);
            })
            .await;
        }
        .with_subscriber(tracing_subscriber::registry().with(layer()))
        .await;
    }
    #[tokio::test]
    async fn nearest_scan_owns_work_and_inherited_task_is_charged_once() {
        async {
            robson_exec::observation::reconciliation(async {
                let outer = current();
                let inner = robson_exec::observation::reconciliation(async {
                    let counts = current();
                    async {
                        tokio::task::yield_now().await;
                    }
                    .instrument(io(1))
                    .await;
                    counts
                })
                .await;
                let task = tokio::spawn(
                    robson_exec::observation::inherit_reconciliation(async {
                        async {
                            tokio::task::yield_now().await;
                        }
                        .instrument(io(1))
                        .await;
                    })
                    .with_current_subscriber(),
                );
                task.await.unwrap();
                assert_eq!(inner.db.load(Ordering::Relaxed), 1);
                assert_eq!(outer.db.load(Ordering::Relaxed), 1, "nested work must not count twice");
            })
            .await;
        }
        .with_subscriber(tracing_subscriber::registry().with(layer()))
        .await;
    }
    struct CountedBackend {
        inner: robson_exec::order_journal::StubJournalBackend,
        actual: AtomicU64,
    }
    #[async_trait::async_trait]
    impl robson_exec::order_journal::JournalBackend for CountedBackend {
        async fn commit(
            &self,
            batch: &robson_exec::order_journal::JournalBatch,
        ) -> Result<(), robson_exec::order_journal::CommitFailure> {
            self.actual.fetch_add(1, Ordering::Relaxed);
            self.inner.commit(batch).instrument(io(1)).await
        }
        async fn attempt_states(&self, v: &str, a: &str, c: &str) -> Result<Vec<bool>, String> {
            self.inner.attempt_states(v, a, c).await
        }
        async fn record_suspension(
            &self,
            row: &robson_exec::order_journal::StreamSuspensionRow,
        ) -> Result<(), robson_exec::order_journal::CommitFailure> {
            self.actual.fetch_add(1, Ordering::Relaxed);
            self.inner.record_suspension(row).instrument(io(1)).await
        }
        async fn upsert_incident(
            &self,
            row: &robson_exec::gate::Incident,
        ) -> Result<(), robson_exec::order_journal::CommitFailure> {
            self.actual.fetch_add(1, Ordering::Relaxed);
            self.inner.upsert_incident(row).instrument(io(1)).await
        }
        async fn release(
            &self,
            row: &robson_exec::order_journal::ReleaseRecord,
        ) -> Result<robson_exec::order_journal::ReleaseCounts, String> {
            self.inner.release(row).await
        }
    }
    fn suspension() -> robson_exec::order_journal::StreamSuspensionRow {
        robson_exec::order_journal::StreamSuspensionRow {
            suspension_id: uuid::Uuid::now_v7(),
            stream_key: "position:observed-test".into(),
            stream_kind: "position",
            failed_seq: None,
            month: None,
            error: "test refusal".into(),
            epoch_id: None,
            suspended_at: chrono::Utc::now(),
        }
    }
    #[tokio::test]
    async fn actual_pending_journal_flush_retains_origin_then_releases_it() {
        use robson_exec::order_journal::{OrderJournal, StubJournalBackend};
        async {
            for _ in 0..16 {
                let backend = Arc::new(CountedBackend {
                    inner: StubJournalBackend::default(),
                    actual: AtomicU64::new(0),
                });
                let journal = OrderJournal::new(
                    backend.clone(),
                    &robson_exec::venue::VenueId::new("observed-test"),
                );
                let counts = robson_exec::observation::reconciliation(async {
                    let counts = current();
                    journal.record_suspension(suspension());
                    tracing::Span::current().record("outcome", 1_u64);
                    counts
                })
                .await;
                assert_eq!(counts.db.load(Ordering::Relaxed), 0);
                let written = journal.flush_pending().await;
                assert_eq!(written, 2, "incident plus suspension use the real retry path");
                assert_eq!(backend.actual.load(Ordering::Relaxed), 2);
                assert_eq!(
                    counts.db.load(Ordering::Relaxed),
                    2,
                    "late IO belongs to the returned scan"
                );
                assert!(!counts.incomplete.load(Ordering::Relaxed));
                assert_eq!(
                    Arc::strong_count(&counts),
                    1,
                    "landed work retains no observation owner"
                );
            }
        }
        .with_subscriber(tracing_subscriber::registry().with(layer()))
        .await;
    }
    #[tokio::test]
    async fn coalesced_origins_are_both_incomplete_and_flush_is_never_duplicated() {
        use robson_exec::order_journal::{OrderJournal, StubJournalBackend};
        async {
            let backend = Arc::new(CountedBackend {
                inner: StubJournalBackend::default(),
                actual: AtomicU64::new(0),
            });
            let journal = OrderJournal::new(
                backend.clone(),
                &robson_exec::venue::VenueId::new("observed-test"),
            );
            let first = robson_exec::observation::reconciliation(async {
                let counts = current();
                journal.record_suspension(suspension());
                tracing::Span::current().record("outcome", 1_u64);
                counts
            })
            .await;
            let second = robson_exec::observation::reconciliation(async {
                let counts = current();
                journal.record_suspension(suspension());
                tracing::Span::current().record("outcome", 1_u64);
                counts
            })
            .await;
            assert!(first.incomplete.load(Ordering::Relaxed));
            assert!(second.incomplete.load(Ordering::Relaxed));
            assert_eq!(journal.flush_pending().await, 2);
            assert_eq!(backend.actual.load(Ordering::Relaxed), 2);
            assert_eq!(first.db.load(Ordering::Relaxed) + second.db.load(Ordering::Relaxed), 2);
        }
        .with_subscriber(tracing_subscriber::registry().with(layer()))
        .await;
    }
    #[tokio::test]
    async fn captured_unmeasured_work_cannot_inherit_a_later_scan() {
        async {
            let reached = Arc::new(AtomicU64::new(0));
            let physical = Arc::clone(&reached);
            let detached = robson_exec::observation::inherit_reconciliation(async move {
                let active = robson_exec::observation::reconciliation_active();
                async {
                    physical.fetch_add(1, Ordering::Relaxed);
                }
                .instrument(io(1))
                .await;
                active
            });
            robson_exec::observation::reconciliation(async {
                let counts = current();
                let active = detached.await;
                assert!(!active, "captured false context must not select measured transport");
                assert_eq!(reached.load(Ordering::Relaxed), 1);
                assert_eq!(
                    counts.db.load(Ordering::Relaxed),
                    0,
                    "parentless barrier prevents ambient attribution"
                );
                assert!(
                    counts.incomplete.load(Ordering::Relaxed),
                    "ambient causal/physical gap is explicit"
                );
                tracing::Span::current().record("outcome", 1_u64);
            })
            .await;
        }
        .with_subscriber(tracing_subscriber::registry().with(layer()))
        .await;
    }
    #[tokio::test]
    async fn unowned_pending_flush_counts_current_physical_prefix_as_incomplete() {
        use robson_exec::order_journal::{OrderJournal, StubJournalBackend};
        async {
            let backend = Arc::new(CountedBackend {
                inner: StubJournalBackend::default(),
                actual: AtomicU64::new(0),
            });
            let journal = OrderJournal::new(
                backend.clone(),
                &robson_exec::venue::VenueId::new("observed-test"),
            );
            journal.record_suspension(suspension());
            robson_exec::observation::reconciliation(async {
                let counts = current();
                let written = journal.flush_pending().await;
                assert_eq!(written, 2);
                assert_eq!(backend.actual.load(Ordering::Relaxed), 2);
                assert_eq!(
                    counts.db.load(Ordering::Relaxed),
                    2,
                    "unowned current work stays in physical prefix"
                );
                assert!(
                    counts.incomplete.load(Ordering::Relaxed),
                    "unknown causality cannot become complete"
                );
                assert!(journal.latch_set(), "observation must not clear the existing fence/latch");
                tracing::Span::current().record("outcome", 1_u64);
            })
            .await;
        }
        .with_subscriber(tracing_subscriber::registry().with(layer()))
        .await;
    }
    #[tokio::test]
    async fn old_origin_flushed_inside_a_new_scan_stays_old_and_counts_once() {
        use robson_exec::order_journal::{OrderJournal, StubJournalBackend};
        async {
            let backend = Arc::new(CountedBackend {
                inner: StubJournalBackend::default(),
                actual: AtomicU64::new(0),
            });
            let journal = OrderJournal::new(
                backend.clone(),
                &robson_exec::venue::VenueId::new("observed-test"),
            );
            let old = robson_exec::observation::reconciliation(async {
                let counts = current();
                journal.record_suspension(suspension());
                tracing::Span::current().record("outcome", 1_u64);
                counts
            })
            .await;
            robson_exec::observation::reconciliation(async {
                let new = current();
                let written = journal.flush_pending().await;
                assert_eq!(written, 2);
                assert_eq!(backend.actual.load(Ordering::Relaxed), 2);
                assert_eq!(old.db.load(Ordering::Relaxed), 2);
                assert_eq!(
                    new.db.load(Ordering::Relaxed),
                    0,
                    "known old work never moves to its caller"
                );
                assert!(!old.incomplete.load(Ordering::Relaxed));
                assert!(!new.incomplete.load(Ordering::Relaxed));
                tracing::Span::current().record("outcome", 1_u64);
            })
            .await;
        }
        .with_subscriber(tracing_subscriber::registry().with(layer()))
        .await;
    }
    proptest::proptest! {
        #[test]
        fn saturation_matches_wide_independent_oracle(initial in proptest::prelude::any::<u64>(), amount in proptest::prelude::any::<u64>()) {
            let counts = Counts::default(); counts.db.store(initial, Ordering::Relaxed);
            let expected = (u128::from(initial) + u128::from(amount)).min(u128::from(u64::MAX)) as u64;
            let actual = counts.add(&counts.db, amount);
            proptest::prop_assert_eq!(actual, expected);
            proptest::prop_assert_eq!(counts.db.load(Ordering::Relaxed), expected);
            proptest::prop_assert_eq!(counts.incomplete.load(Ordering::Relaxed), u128::from(initial) + u128::from(amount) > u128::from(u64::MAX));
        }
        #[test]
        fn async_schedules_count_reached_work_not_poll_count(order in proptest::collection::vec(proptest::prelude::any::<bool>(), 0..32)) {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async {
                async {
                    robson_exec::observation::reconciliation(async {
                        let counts = current();
                        let reached = Arc::new(AtomicU64::new(0));
                        let mut tasks = Vec::new();
                        for spawn in &order {
                            let physical = Arc::clone(&reached);
                            let work = async move { async { tokio::task::yield_now().await; physical.fetch_add(1, Ordering::Relaxed); }.instrument(io(1)).await; };
                            if *spawn { tasks.push(tokio::spawn(robson_exec::observation::inherit_reconciliation(work).with_current_subscriber())); }
                            else { work.await; }
                        }
                        for task in tasks { task.await.unwrap(); }
                        assert_eq!(reached.load(Ordering::Relaxed), order.len() as u64);
                        assert_eq!(counts.db.load(Ordering::Relaxed), reached.load(Ordering::Relaxed));
                    }).await;
                }.with_subscriber(tracing_subscriber::registry().with(layer())).await;
            });
        }
    }
    #[cfg(feature = "postgres")]
    #[sqlx::test(migrations = "../migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn real_history_boundaries_count_success_and_failed_preparation(pool: sqlx::PgPool) {
        async {
            robson_exec::observation::reconciliation(async {
                let counts = current();
                let month = chrono::DateTime::parse_from_rfc3339("2027-03-01T00:00:00Z")
                    .unwrap()
                    .with_timezone(&chrono::Utc);
                let ok = robson_store::find_positions_overlapping_month(
                    &pool,
                    uuid::Uuid::now_v7(),
                    month,
                )
                .await;
                assert!(ok.is_ok());
                assert_eq!(counts.db.load(Ordering::Relaxed), 1);
                // Schema failure is setup outside the observed query delta, not a new business
                // path.
                sqlx::query("ALTER TABLE positions_current RENAME TO observation_hidden_positions")
                    .execute(&pool)
                    .await
                    .unwrap();
                let failed = robson_store::find_positions_overlapping_month(
                    &pool,
                    uuid::Uuid::now_v7(),
                    month,
                )
                .await;
                assert!(failed.is_err());
                assert_eq!(
                    counts.db.load(Ordering::Relaxed),
                    2,
                    "failed preparation is still an attempted query"
                );
            })
            .await;
        }
        .with_subscriber(tracing_subscriber::registry().with(layer()))
        .await;
    }

    /// `job`'s global values: its outcomes (success, error, cancelled), its
    /// crossings, its incomplete operations, its observations and their work.
    fn job_metrics(job: Job) -> [u64; 7] {
        let label = JOBS[job as usize];
        let outcome = |outcome: &str| JOB_OUTCOMES.with_label_values(&[label, outcome]).get();
        let work = JOB_WORK.with_label_values(&[label]);
        [
            outcome("success"),
            outcome("error"),
            outcome("cancelled"),
            JOB_OVER.with_label_values(&[label]).get(),
            JOB_INCOMPLETE.with_label_values(&[label]).get(),
            work.get_sample_count(),
            work.get_sample_sum() as u64,
        ]
    }

    async fn attempts(n: u64) {
        for _ in 0..n {
            async {}.instrument(io(1)).await;
        }
    }

    /// 8p-O: the nearest root owns each attempt, a job's or a reconciliation
    /// scan's, either way round; a scan's work moves no job metric.
    #[tokio::test]
    async fn job_and_reconciliation_roots_each_own_their_attempts() {
        let _serial = JOB_METRICS.lock().await;
        let before = job_metrics(Job::BoundaryApply);
        async {
            robson_exec::observation::reconciliation(async {
                let scan = current();
                attempts(16).await;
                job(Job::BoundaryApply, async {
                    attempts(3).await;
                    Ok::<_, ()>(())
                })
                .await
                .unwrap();
                assert_eq!(scan.db.load(Ordering::Relaxed), 16, "the nested job's are its own");
                assert!(scan.over.load(Ordering::Relaxed));
                tracing::Span::current().record("outcome", 1_u64);
            })
            .await;
            job(Job::BoundaryApply, async {
                attempts(2).await;
                robson_exec::observation::reconciliation(async {
                    attempts(20).await;
                    assert_eq!(current().db.load(Ordering::Relaxed), 20);
                    tracing::Span::current().record("outcome", 1_u64);
                })
                .await;
                Err::<(), _>(())
            })
            .await
            .unwrap_err();
        }
        .with_subscriber(tracing_subscriber::registry().with(layer()))
        .await;
        let after = job_metrics(Job::BoundaryApply);
        let delta: Vec<u64> =
            after.iter().zip(before).map(|(after, before)| after - before).collect();
        assert_eq!(delta, [1, 1, 0, 0, 0, 2, 5], "two operations of 3 and 2 attempts, no crossing");
    }

    /// 8p-O, a loop of sub-operations: each job operation nested in a job is
    /// one unit of its parent's score, so a tick that loops over applies
    /// crosses 15 by itself (9 + 7 > 15) while ordinary ticks around it (9 + 1)
    /// and every apply (7) stay under it.
    #[tokio::test]
    async fn a_loop_of_sub_operations_crosses_only_its_tick() {
        let _serial = JOB_METRICS.lock().await;
        let (tick, apply) = (job_metrics(Job::BoundaryTick), job_metrics(Job::BoundaryApply));
        async {
            for applies in [1, 1, 7, 1, 1] {
                let poll = async {
                    attempts(9).await;
                    for _ in 0..applies {
                        let one = async {
                            attempts(7).await;
                            Ok::<_, ()>(())
                        };
                        job(Job::BoundaryApply, one).await?;
                    }
                    Ok::<_, ()>(())
                };
                job(Job::BoundaryTick, poll).await.unwrap();
            }
        }
        .with_subscriber(tracing_subscriber::registry().with(layer()))
        .await;
        let delta =
            |after: [u64; 7], before: [u64; 7]| [after[3] - before[3], after[5] - before[5]];
        assert_eq!(delta(job_metrics(Job::BoundaryTick), tick), [1, 5], "one tick crosses");
        assert_eq!(delta(job_metrics(Job::BoundaryApply), apply), [0, 11], "no apply crosses");
    }

    /// 8p-O: a job's attempts move none of a reconciliation scan's global
    /// counters (a peer's scans can only add far fewer meanwhile).
    #[tokio::test]
    async fn a_job_moves_no_reconciliation_counter() {
        let _serial = JOB_METRICS.lock().await;
        let before = DB.get();
        let before_job = job_metrics(Job::BoundaryZeroReset);
        let work = async {
            attempts(10_000).await;
            Ok::<_, ()>(())
        };
        job(Job::BoundaryZeroReset, work)
            .with_subscriber(tracing_subscriber::registry().with(layer()))
            .await
            .unwrap();
        assert!(DB.get() - before < 10_000, "a job's attempts are not a scan's");
        let after_job = job_metrics(Job::BoundaryZeroReset);
        assert_eq!(after_job[5] - before_job[5], 1);
        assert_eq!(after_job[6] - before_job[6], 10_000);
    }

    proptest::proptest! {
        /// Guardrails §1.1 and §1.2 (8p-O): over any sequence of a job's
        /// operations each counter equals its operations: one outcome each (a
        /// dropped one cancelled and incomplete), one crossing for each above
        /// 15 attempts and none at or below, and every attempt in its work.
        #[test]
        fn job_counters_equal_their_operations(operations in proptest::collection::vec((0_u64..=40, 0_u8..3), 0..8)) {
            let _serial = JOB_METRICS.blocking_lock();
            let before = job_metrics(Job::BoundaryTick);
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async {
                for &(n, end) in &operations {
                    let work = async move {
                        attempts(n).await;
                        match end {
                            0 => Ok(()),
                            1 => Err(()),
                            _ => std::future::pending().await,
                        }
                    };
                    let mut root = Box::pin(job(Job::BoundaryTick, work));
                    let polled = poll_fn(|cx| Poll::Ready(root.as_mut().poll(cx))).await;
                    assert_eq!(polled.is_pending(), end == 2, "a pending operation is dropped");
                }
            }.with_subscriber(tracing_subscriber::registry().with(layer())));
            let after = job_metrics(Job::BoundaryTick);
            let ends = |end: u8| operations.iter().filter(|o| o.1 == end).count() as u64;
            let over = operations.iter().filter(|o| o.0 > 15).count() as u64;
            let work: u64 = operations.iter().map(|o| o.0).sum();
            let expected = [ends(0), ends(1), ends(2), over, ends(2), operations.len() as u64, work];
            let delta: Vec<u64> = after.iter().zip(before).map(|(after, before)| after - before).collect();
            proptest::prop_assert_eq!(delta, expected.to_vec());
        }
    }
}

#[cfg(all(test, feature = "crash-points"))]
#[path = "operation_observation_http_tests.rs"]
mod http_tests;
