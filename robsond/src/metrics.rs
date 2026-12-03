//! Prometheus metrics for robsond.
//!
//! Exposes counters and gauges for operational monitoring:
//!
//! - `robsond_cycles_total` — completed engine cycles (market tick processing)
//! - `robsond_orders_total` — exchange orders placed (entry + exit)
//! - `robsond_risk_denials_total` — risk gate rejections, labelled by check
//! - `robsond_detector_rearms_after_failure_total` — detectors re-armed after
//!   an admission failed before the executor, labelled by flow
//! - `robsond_position_pnl` — realized PnL per closed position
//! - `robsond_active_positions` — currently open position count
//! - `robsond_stale_active_positions` — open book positions missing on exchange
//! - `robsond_reconciliation_scans_total` — completed reconciliation scans by
//!   result
//! - `robsond_reconciliation_scan_in_progress` — reconciliation scan currently
//!   running
//! - `robsond_reconciliation_last_attempt_timestamp_seconds` — last scan start
//!   time
//! - `robsond_reconciliation_last_completed_timestamp_seconds` — last completed
//!   scan time
//! - `robsond_monthly_halt_active` — MonthlyHalt circuit breaker (0 or 1)
//! - `robsond_monthly_budget_basis_invalid` — ADR-0051 §1 accounting alarm (0
//!   or 1)
//! - `robsond_monthly_budget_basis_last_read_timestamp_seconds` — last time
//!   that alarm read the persisted basis
//! - `robsond_month_boundary_pending` — the current month's reset has not
//!   landed (0 or 1)
//! - `robsond_boundary_snapshot_pending` — a balance account's current month
//!   owes a boundary snapshot that is not complete, by venue (ADR-0056 step
//!   8p-2)
//! - `robsond_budget_model_shadow_slots_delta` — dormant ADR-0051 NFS slots
//!   minus HWM slots
//! - `robsond_market_data_ws_failures_total` — failed WS attempts by endpoint
//! - `robsond_funding_sagas_blocked` — started funding sagas no route can
//!   progress
//! - `robsond_sse_connections` — currently connected SSE clients on `/events`
//! - `robsond_sse_events_total` — public SSE events sent, labelled by event
//!   type
//! - `robsond_sse_disconnects_total` — SSE stream terminations on `/events`
//! - `robsond_unpermitted_mutations_total` — venue mutations without an
//!   operation permit (ADR-0056 step 7)
//! - `robsond_aborted_operations_total` — operations dropped before completing
//! - `robsond_api_slot_busy_total` — API requests refused on a full slot class,
//!   labelled by class
//! - `robsond_graceful_stop_total` — stops, labelled by result
//! - `robsond_unclean_start` — why this process's start counts as unclean
//! - `robsond_streams_suspended` — event-log streams refusing appends, by kind
//! - `robsond_query_audit_failures_after_venue_work_total` — query audit writes
//!   that failed after their venue work, the outcome kept
//! - `robsond_admission_fence_closed` — the admission fence is closed, labelled
//!   by the reason of each open incident (ADR-0056 step 7, PR F)
//! - `robsond_recovery_incidents_open` — open incidents, by reason
//! - `robsond_orphan_cancel_withheld_total` — orphan `ins-` cancels the veto
//!   withheld
//! - `robsond_orphan_cancel_withheld_overflow_total` — of those, the ones past
//!   the report's 500 entries
//! - `robsond_orphan_cancel_owned_total` — `ins-` orders outside the scan's
//!   covered set that the sweep left alone because a live operation or a leg
//!   owns them (ADR-0056 step 7, PR O)
//! - `robsond_untracked_close_deferred_total` — UNTRACKED closes deferred to
//!   the next scan because a live entry held their symbol and side (PR O)
//! - `robsond_entry_refused_ownership_total` — entries refused at their send
//!   because a sweep's close held their symbol and side (PR O)
//! - `robsond_leg_settlement_pending` — balance-account legs the latest
//!   settlement barrier read found unsettled (ADR-0056 step 8l-2)
//! - `robsond_cash_impaired` — 1 while the latest cash read found `E(now)`
//!   impaired by late evidence (ADR-0056 step 8l-3a)
//! - `robsond_cash_conclusions_total{outcome}` — cash writer attempts by
//!   outcome: `clean`, `missing`, `extra`, `refused` or `uncertain` (ADR-0056
//!   step 8l-3b)
//! - `robsond_cash_reanchors_total{direction}` — re-anchors: committed ones by
//!   the flows they wrote (`none`, `withdrawal`, `contribution`, `both`) or
//!   `recovery`; `refused`, or `uncertain` without a COMMIT answer (ADR-0056
//!   step 8l-5)
//! - `robsond_spot_external_flows_total{kind}` — attested flows written, by
//!   `withdrawal` or `contribution` (ADR-0056 step 8l-5)
//! - `robsond_withdrawal_fence{venue}` — 1 while the latest cash read found an
//!   attested withdrawal in the current UTC month (ADR-0056 step 8l-5)
//! - the balance scan's route (ADR-0056 step 8k-3c; registered with the route's
//!   `SCAN_METRICS`, every finite series at 0):
//!   `robsond_balance_scans_total{outcome}`,
//!   `robsond_balance_scan_refusals_total{stage, reason}`,
//!   `robsond_balance_scan_attempts_total`,
//!   `robsond_balance_scan_weight_total`,
//!   `robsond_balance_scan_last_concluded_timestamp_seconds`,
//!   `robsond_cash_observation_retries_total`, `robsond_spot_btc_conflict`,
//!   `robsond_spot_btc_conflicts_total{finding}` and
//!   `robsond_balance_recovery_withheld_total{kind}`

use std::sync::LazyLock;

use prometheus::{
    self, register_counter, register_counter_vec, register_gauge, register_gauge_vec,
    register_int_gauge, register_int_gauge_vec, Counter, CounterVec, Gauge, GaugeVec, IntGauge,
    IntGaugeVec,
};

/// Local capability refusals. No unbounded identity labels.
pub static VENUE_CAPABILITY_REFUSALS: LazyLock<Counter> = LazyLock::new(|| {
    register_counter!(
        "robsond_venue_capability_refusals_total",
        "Entry work refused by venue capabilities"
    )
    .expect("failed to register robsond_venue_capability_refusals_total")
});

/// Total completed engine cycles (each market tick processed).
pub static CYCLES: LazyLock<CounterVec> = LazyLock::new(|| {
    register_counter_vec!(
        "robsond_cycles_total",
        "Total completed engine cycles",
        &["result"] // result: success, error
    )
    .expect("failed to register robsond_cycles_total")
});

/// Total exchange orders placed.
pub static ORDERS: LazyLock<CounterVec> = LazyLock::new(|| {
    register_counter_vec!(
        "robsond_orders_total",
        "Total exchange orders placed",
        &["side"] // side: entry, exit
    )
    .expect("failed to register robsond_orders_total")
});

/// Risk gate denials, labelled by which check failed.
pub static RISK_DENIALS: LazyLock<CounterVec> = LazyLock::new(|| {
    register_counter_vec!(
        "robsond_risk_denials_total",
        "Risk gate rejections by check type",
        &["check"] // check: max_open_positions, total_exposure, etc.
    )
    .expect("failed to register robsond_risk_denials_total")
});

/// Detectors re-armed after an admission failed before the executor (ADR-0051
/// Recovery), labelled by flow: `signal`, `approval`, `approval_expiry`. Each
/// is a position a database failure would otherwise have left Armed and idle
/// until a restart. A rate that keeps rising means admissions keep failing.
pub static DETECTOR_REARMS_AFTER_FAILURE: LazyLock<CounterVec> = LazyLock::new(|| {
    register_counter_vec!(
        "robsond_detector_rearms_after_failure_total",
        "Detectors re-armed after an admission failed before the executor",
        &["flow"]
    )
    .expect("failed to register robsond_detector_rearms_after_failure_total")
});

/// Zero series for every flow, so the counter exports from startup and the
/// first re-arm shows as an increase.
pub fn init_detector_rearms_after_failure() {
    for flow in ["signal", "approval", "approval_expiry"] {
        DETECTOR_REARMS_AFTER_FAILURE.with_label_values(&[flow]);
    }
}

/// 1 once a bounded send went out without its journal row, journal history
/// was discarded, an operation was aborted, a venue mutation ran without a
/// permit or an event-log stream was suspended (ADR-0056 step 7). Stays until
/// restart, and from PR P admissions stay closed while it is set.
pub static JOURNAL_LATCH: LazyLock<Gauge> = LazyLock::new(|| {
    register_gauge!(
        "robsond_journal_latch",
        "1 when a send went out without its journal row or journal history was discarded"
    )
    .expect("failed to register robsond_journal_latch")
});

/// Intents with something that has not landed in the journal yet.
pub static JOURNAL_RETRY_SET_DEPTH: LazyLock<Gauge> = LazyLock::new(|| {
    register_gauge!(
        "robsond_journal_retry_set_depth",
        "Intents waiting for their journal rows to land"
    )
    .expect("failed to register robsond_journal_retry_set_depth")
});

/// Sends the journal authorized without being able to keep their id, so
/// non-reuse rests on the id being fresh. Process-local: it resets on restart.
/// It counts those authorizations, not a verified inventory of orders with no
/// row: a later write may still land, or the adapter may refuse locally.
pub static JOURNAL_NON_REUSE_IDS_LOST: LazyLock<Gauge> = LazyLock::new(|| {
    register_gauge!(
        "robsond_journal_non_reuse_ids_lost",
        "Sends whose client id the order journal could not retain"
    )
    .expect("failed to register robsond_journal_non_reuse_ids_lost")
});

/// Statements charged to the journal (guardrails §1.1): what each commit plans
/// to run, so a commit that failed before sending anything is charged in full.
pub static JOURNAL_STATEMENTS: LazyLock<Gauge> = LazyLock::new(|| {
    register_gauge!(
        "robsond_journal_statements",
        "Statements charged by the order journal: planned per commit"
    )
    .expect("failed to register robsond_journal_statements")
});

/// The most statements charged to one journal operation since the start. The
/// reviewed bound is `OPERATION_STATEMENT_BOUND`.
pub static JOURNAL_OPERATION_STATEMENTS_MAX: LazyLock<Gauge> = LazyLock::new(|| {
    register_gauge!(
        "robsond_journal_operation_statements_max",
        "Most statements charged to one order journal operation"
    )
    .expect("failed to register robsond_journal_operation_statements_max")
});

/// Journal operations that went past their reviewed statement bound.
pub static JOURNAL_OPERATIONS_OVER_STATEMENT_BOUND: LazyLock<Gauge> = LazyLock::new(|| {
    register_gauge!(
        "robsond_journal_operations_over_statement_bound",
        "Order journal operations past their reviewed statement bound"
    )
    .expect("failed to register robsond_journal_operations_over_statement_bound")
});

/// Venue mutations that reached the choke point without an operation permit
/// while the daemon was open (ADR-0056 step 7). Each sets the journal latch;
/// once the daemon is stopping such a mutation is refused, not counted.
pub static UNPERMITTED_MUTATIONS: LazyLock<Counter> = LazyLock::new(|| {
    register_counter!(
        "robsond_unpermitted_mutations_total",
        "Venue mutations sent without an operation permit"
    )
    .expect("failed to register robsond_unpermitted_mutations_total")
});

/// Venue mutations a read-only process refused at the choke point, by
/// reason (PS-1): nothing sent, no latch, no incident; each pages.
pub static REFUSED_MUTATIONS: LazyLock<CounterVec> = LazyLock::new(|| {
    register_counter_vec!(
        "robsond_venue_mutation_refused_total",
        "Venue mutations refused by a read-only process",
        &["reason"]
    )
    .expect("failed to register robsond_venue_mutation_refused_total")
});

/// Operations whose permit was dropped before they completed: cancelled or
/// panicked mid-flight. Each sets the journal latch.
pub static ABORTED_OPERATIONS: LazyLock<Counter> = LazyLock::new(|| {
    register_counter!("robsond_aborted_operations_total", "Operations dropped before completing")
        .expect("failed to register robsond_aborted_operations_total")
});

/// API requests answered 503 `busy` because their slot class was full, by
/// class: `ordinary` or `protective`.
pub static API_SLOT_BUSY: LazyLock<CounterVec> = LazyLock::new(|| {
    register_counter_vec!(
        "robsond_api_slot_busy_total",
        "API requests refused because their slot class was full",
        &["class"]
    )
    .expect("failed to register robsond_api_slot_busy_total")
});

/// Stops, by result: `clean`, or why it was not. Counted as the process exits,
/// so a scrape may never see it; the durable record is the epoch's marker and
/// the next start's [`UNCLEAN_START`].
pub static GRACEFUL_STOP: LazyLock<CounterVec> = LazyLock::new(|| {
    register_counter_vec!("robsond_graceful_stop_total", "Graceful stops by result", &["result"])
        .expect("failed to register robsond_graceful_stop_total")
});

/// 1 for the reason this process's start counts as unclean: `no_predecessor`,
/// `no_marker`, or `marker_version` (a predecessor that marked below version
/// 2, which binaries before the fence PR write). From PR F an unclean start
/// opens `unclean_start` and starts fenced.
pub static UNCLEAN_START: LazyLock<GaugeVec> = LazyLock::new(|| {
    register_gauge_vec!(
        "robsond_unclean_start",
        "Why this process's start counts as unclean (1 for the reason)",
        &["reason"]
    )
    .expect("failed to register robsond_unclean_start")
});

/// Query audit writes that failed after their venue work, the outcome kept
/// (ADR-0056 step 7, PR P): a tick's or `/panic`'s other legs still ran.
pub static QUERY_AUDIT_FAILURES_AFTER_VENUE_WORK: LazyLock<Counter> = LazyLock::new(|| {
    register_counter!(
        "robsond_query_audit_failures_after_venue_work_total",
        "Query audit writes that failed after their venue work; the venue outcome was kept"
    )
    .expect("failed to register robsond_query_audit_failures_after_venue_work_total")
});

/// Event-log streams that refuse appends, by `kind` (`position`, `system`):
/// suspended in this process, or loaded at start and not repaired (ADR-0056
/// step 7, PR P). A suspended system stream makes its month's accounting
/// invalid, current or history (PR F).
pub static STREAMS_SUSPENDED: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    register_int_gauge_vec!(
        "robsond_streams_suspended",
        "Event-log streams refusing appends, by kind",
        &["kind"]
    )
    .expect("failed to register robsond_streams_suspended")
});

/// Balance-account legs the latest settlement barrier read found unsettled
/// (ADR-0056 step 8l-2, v16 §3.7.3). Set by every read; absent until the
/// first, and no production path reads the barrier yet.
pub static LEG_SETTLEMENT_PENDING: LazyLock<IntGauge> = LazyLock::new(|| {
    register_int_gauge!(
        "robsond_leg_settlement_pending",
        "Balance-account legs the latest settlement barrier read found unsettled"
    )
    .expect("failed to register robsond_leg_settlement_pending")
});

pub fn observe_leg_settlement_pending(legs: u64) {
    LEG_SETTLEMENT_PENDING.set(i64::try_from(legs).unwrap_or(i64::MAX));
}

/// 1 while the latest cash read found `E(now)` impaired by late evidence
/// (ADR-0056 step 8l-3a, PLAN-r4 §6.10): the current month is invalid. Set by
/// every read; absent until the first, and no production path reads yet.
pub static CASH_IMPAIRED: LazyLock<IntGauge> = LazyLock::new(|| {
    register_int_gauge!("robsond_cash_impaired", "1 while E(now) is impaired by late evidence")
        .expect("failed to register robsond_cash_impaired")
});

pub fn observe_cash_impaired(impaired: bool) {
    CASH_IMPAIRED.set(i64::from(impaired));
}

/// Cash writer attempts by outcome (ADR-0056 step 8l-3b): a published
/// conclusion is `clean`, `missing` or `extra` by its Δ; one that wrote
/// nothing is `refused`; a COMMIT without an answer is `uncertain`. No
/// production writer yet.
pub static CASH_CONCLUSIONS: LazyLock<CounterVec> = LazyLock::new(|| {
    register_counter_vec!("robsond_cash_conclusions_total", "Cash writer attempts by outcome", &[
        "outcome"
    ])
    .expect("failed to register robsond_cash_conclusions_total")
});

pub fn observe_cash_conclusion(outcome: &str) {
    CASH_CONCLUSIONS.with_label_values(&[outcome]).inc();
}

/// A balance account's budget denial or exhaustion that a final snapshot did
/// not confirm for MonthlyHalt (ADR-0056 step 8l-8b1): a correction-only
/// closure, another month, or an invalid read.
pub static BALANCE_HALT_NOT_CONFIRMED: LazyLock<prometheus::IntCounter> = LazyLock::new(|| {
    prometheus::register_int_counter!(
        "robsond_balance_halt_not_confirmed_total",
        "Balance MonthlyHalt evaluations a final snapshot did not confirm"
    )
    .expect("failed to register robsond_balance_halt_not_confirmed_total")
});

pub fn observe_balance_halt_not_confirmed() {
    BALANCE_HALT_NOT_CONFIRMED.inc();
}

/// Engine capital syncs from balance snapshots by result (ADR-0056 step
/// 8l-8c1): applied, stale, invalid, other_month, refused, failure.
pub static ENGINE_CAPITAL_SYNC: LazyLock<CounterVec> = LazyLock::new(|| {
    register_counter_vec!(
        "robsond_engine_capital_sync_total",
        "Engine capital syncs from balance snapshots by result",
        &["result"]
    )
    .expect("failed to register robsond_engine_capital_sync_total")
});

pub fn observe_engine_capital_sync(result: &str) {
    ENGINE_CAPITAL_SYNC.with_label_values(&[result]).inc();
}

/// Boundary publications healed by venue (ADR-0056 step 8p-6, C-3 §4): a
/// reset or recalibration appended before a crash or a lost answer, applied
/// by a later poll.
pub static BOUNDARY_PUBLICATION_HEALS: LazyLock<CounterVec> = LazyLock::new(|| {
    register_counter_vec!(
        "robsond_boundary_publication_heals_total",
        "Boundary publications applied by a later poll, by venue",
        &["venue"]
    )
    .expect("failed to register robsond_boundary_publication_heals_total")
});

pub fn observe_boundary_publication_heal(venue: &str) {
    BOUNDARY_PUBLICATION_HEALS.with_label_values(&[venue]).inc();
}

/// Re-anchors by direction (ADR-0056 step 8l-5); no production composition
/// yet.
pub static CASH_REANCHORS: LazyLock<CounterVec> = LazyLock::new(|| {
    register_counter_vec!("robsond_cash_reanchors_total", "Cash re-anchors by direction", &[
        "direction"
    ])
    .expect("failed to register robsond_cash_reanchors_total")
});

pub fn observe_cash_reanchor(direction: &str) {
    CASH_REANCHORS.with_label_values(&[direction]).inc();
}

/// Attested external flows a re-anchor wrote, by kind (ADR-0056 step 8l-5).
pub static SPOT_EXTERNAL_FLOWS: LazyLock<CounterVec> = LazyLock::new(|| {
    register_counter_vec!("robsond_spot_external_flows_total", "Attested flows by kind", &["kind"])
        .expect("failed to register robsond_spot_external_flows_total")
});

pub fn observe_external_flow(kind: &str) {
    SPOT_EXTERNAL_FLOWS.with_label_values(&[kind]).inc();
}

/// 1 while the latest cash read found an attested withdrawal attributed to
/// the current UTC month (ADR-0056 step 8l-5): admissions wait for the next
/// boundary. Set by every read; no production path reads yet.
pub static WITHDRAWAL_FENCE: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    register_int_gauge_vec!("robsond_withdrawal_fence", "1 while a withdrawal fences the month", &[
        "venue"
    ])
    .expect("failed to register robsond_withdrawal_fence")
});

pub fn observe_withdrawal_fence(venue: &str, fenced: bool) {
    WITHDRAWAL_FENCE.with_label_values(&[venue]).set(i64::from(fenced));
}

/// Publish how many streams of each kind are suspended; both kinds export,
/// at 0 from startup.
pub fn observe_streams_suspended(positions: usize, systems: usize) {
    let count = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
    STREAMS_SUSPENDED.with_label_values(&["position"]).set(count(positions));
    STREAMS_SUSPENDED.with_label_values(&["system"]).set(count(systems));
}

/// 1 for each reason the admission fence is closed by: the reason of an open
/// incident, or `unknown` for a fence closed with none on record here (ADR-0056
/// step 7, PR F). Every label exports from startup, at 0 while the fence is
/// open, so an absent series means a missing daemon, not an open fence.
pub static ADMISSION_FENCE_CLOSED: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    register_int_gauge_vec!(
        "robsond_admission_fence_closed",
        "The admission fence is closed, by the reason of each open incident",
        &["reason"]
    )
    .expect("failed to register robsond_admission_fence_closed")
});

/// Open incidents, by reason: 0 or 1, one open incident per reason at most.
pub static RECOVERY_INCIDENTS_OPEN: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    register_int_gauge_vec!(
        "robsond_recovery_incidents_open",
        "Open recovery incidents, by reason",
        &["reason"]
    )
    .expect("failed to register robsond_recovery_incidents_open")
});

/// Orphan `ins-` orders the sweep's veto withheld, once per order and scan
/// (ADR-0056 step 7, PR F, design §2.9).
pub static ORPHAN_CANCEL_WITHHELD: LazyLock<Counter> = LazyLock::new(|| {
    register_counter!(
        "robsond_orphan_cancel_withheld_total",
        "Orphan insurance-stop cancels withheld while an incident is open or the latch set"
    )
    .expect("failed to register robsond_orphan_cancel_withheld_total")
});

/// Withheld orders past the report's 500 entries: withheld all the same.
pub static ORPHAN_CANCEL_WITHHELD_OVERFLOW: LazyLock<Counter> = LazyLock::new(|| {
    register_counter!(
        "robsond_orphan_cancel_withheld_overflow_total",
        "Withheld orphan cancels past the report's capacity; the veto still applied"
    )
    .expect("failed to register robsond_orphan_cancel_withheld_overflow_total")
});

/// `ins-` orders outside the scan's covered set that the orphan sweep did not
/// cancel because ownership revalidation found them owned: registered to a
/// live operation, or recorded on a leg since the scan read the legs
/// (ADR-0056 step 7, PR O). Once per order and scan.
pub static ORPHAN_CANCEL_OWNED: LazyLock<Counter> = LazyLock::new(|| {
    register_counter!(
        "robsond_orphan_cancel_owned_total",
        "Insurance-stop orders outside the covered set that the sweep kept because they are owned"
    )
    .expect("failed to register robsond_orphan_cancel_owned_total")
});

/// UNTRACKED closes the sweep deferred to its next scan because a live entry
/// held their symbol and side (ADR-0056 step 7, PR O). Once per position and
/// scan.
pub static UNTRACKED_CLOSE_DEFERRED: LazyLock<Counter> = LazyLock::new(|| {
    register_counter!(
        "robsond_untracked_close_deferred_total",
        "UNTRACKED closes deferred because a live entry held their symbol and side"
    )
    .expect("failed to register robsond_untracked_close_deferred_total")
});

/// Entries refused at their send, a typed no-send, because a sweep's close
/// held their symbol and side (ADR-0056 step 7, PR O).
pub static ENTRY_REFUSED_OWNERSHIP: LazyLock<Counter> = LazyLock::new(|| {
    register_counter!(
        "robsond_entry_refused_ownership_total",
        "Entries refused at their send because a sweep close held their symbol and side"
    )
    .expect("failed to register robsond_entry_refused_ownership_total")
});

/// Publish the fence and the open incidents; every reason exports.
pub fn observe_fence(journal: &robson_exec::order_journal::OrderJournal) {
    let gate = journal.gate();
    let fenced = gate.fenced();
    let open = gate.open_incidents();
    for reason in robson_exec::gate::IncidentReason::ALL {
        let is_open = open.iter().any(|incident| incident.reason == reason);
        let label = reason.as_str();
        RECOVERY_INCIDENTS_OPEN.with_label_values(&[label]).set(i64::from(is_open));
        ADMISSION_FENCE_CLOSED
            .with_label_values(&[label])
            .set(i64::from(fenced && is_open));
    }
    ADMISSION_FENCE_CLOSED
        .with_label_values(&["unknown"])
        .set(i64::from(fenced && open.is_empty()));
}

/// Zero series for the gate's metrics, so they export from startup.
pub fn init_operation_gate_metrics() {
    LazyLock::force(&UNPERMITTED_MUTATIONS);
    LazyLock::force(&QUERY_AUDIT_FAILURES_AFTER_VENUE_WORK);
    LazyLock::force(&ABORTED_OPERATIONS);
    // Absent until a stop is first behind its plan, which an alert must not
    // read as healthy: 0 from startup, when nothing is behind yet.
    LazyLock::force(&INSURANCE_STOP_STALE_POSITIONS);
    LazyLock::force(&ORPHAN_CANCEL_WITHHELD);
    LazyLock::force(&ORPHAN_CANCEL_WITHHELD_OVERFLOW);
    LazyLock::force(&ORPHAN_CANCEL_OWNED);
    LazyLock::force(&UNTRACKED_CLOSE_DEFERRED);
    LazyLock::force(&ENTRY_REFUSED_OWNERSHIP);
    for class in ["ordinary", "protective"] {
        API_SLOT_BUSY.with_label_values(&[class]);
    }
}

/// Counts what the operation gate reports.
pub struct GateMetrics;

impl robson_exec::gate::GateObserver for GateMetrics {
    fn unpermitted_mutation(&self) {
        UNPERMITTED_MUTATIONS.inc();
    }

    fn operation_aborted(&self, _kind: robson_exec::gate::OperationKind) {
        ABORTED_OPERATIONS.inc();
    }

    fn entry_refused_ownership(&self) {
        ENTRY_REFUSED_OWNERSHIP.inc();
    }

    fn mutation_refused(&self, reason: robson_exec::gate::ReadOnlyReason) {
        REFUSED_MUTATIONS.with_label_values(&[reason.as_str()]).inc();
    }
}

/// Publish the journal's latch, retry-set depth and statement counts.
pub fn observe_order_journal(journal: &robson_exec::order_journal::OrderJournal) {
    JOURNAL_LATCH.set(if journal.latch_set() { 1.0 } else { 0.0 });
    JOURNAL_RETRY_SET_DEPTH.set(journal.retry_set_depth() as f64);
    JOURNAL_NON_REUSE_IDS_LOST.set(journal.non_reuse_ids_lost() as f64);
    JOURNAL_STATEMENTS.set(journal.statements_total() as f64);
    JOURNAL_OPERATION_STATEMENTS_MAX.set(f64::from(journal.operation_statements_max()));
    JOURNAL_OPERATIONS_OVER_STATEMENT_BOUND.set(journal.operations_over_statement_bound() as f64);
}

/// Realized PnL per closed position (gauge — set once per close event).
pub static POSITION_PNL: LazyLock<GaugeVec> = LazyLock::new(|| {
    register_gauge_vec!("robsond_position_pnl", "Realized PnL for closed positions", &[
        "position_id"
    ])
    .expect("failed to register robsond_position_pnl")
});

/// Currently open position count.
pub static ACTIVE_POSITIONS: LazyLock<Gauge> = LazyLock::new(|| {
    register_gauge!("robsond_active_positions", "Number of currently open positions")
        .expect("failed to register robsond_active_positions")
});

/// Open book positions that are missing on the exchange and require
/// reconciliation.
pub static STALE_ACTIVE_POSITIONS: LazyLock<Gauge> = LazyLock::new(|| {
    register_gauge!(
        "robsond_stale_active_positions",
        "Number of open book positions missing on the exchange"
    )
    .expect("failed to register robsond_stale_active_positions")
});

/// Open positions whose exchange-side insurance stop is known to sit behind
/// the software stop plan because a placement or re-placement failed
/// (ADR-0039). Non-zero means daemon-down exposure is wider than one rung
/// until the tick-cadence retry heals it.
pub static INSURANCE_STOP_STALE_POSITIONS: LazyLock<Gauge> = LazyLock::new(|| {
    register_gauge!(
        "robsond_insurance_stop_stale_positions",
        "Number of open positions whose exchange insurance stop is behind the software stop plan"
    )
    .expect("failed to register robsond_insurance_stop_stale_positions")
});

/// Exchange-reconciliation scans, labelled by `completed` or `error`.
///
/// This is owned exclusively by `ReconciliationWorker`. Startup and periodic
/// scans use the same instrumentation path, so a process that never completes
/// its startup scan cannot look healthy merely because the periodic task has
/// not been spawned yet. `completed` means the worker's top-level scan returned
/// `Ok`; best-effort substeps that already log and continue remain outside this
/// liveness signal and must not be inferred as fully healthy from it.
pub static RECONCILIATION_SCANS: LazyLock<CounterVec> = LazyLock::new(|| {
    register_counter_vec!(
        "robsond_reconciliation_scans_total",
        "Completed exchange reconciliation scans by result",
        &["result"]
    )
    .expect("failed to register robsond_reconciliation_scans_total")
});

/// Whether the singleton reconciliation worker currently has a scan in flight.
///
/// A value stuck at 1 while the last-completed timestamp ages exposes a hung or
/// panicked exchange call. Production starts exactly one reconciliation scan
/// at a time; startup completes before the periodic worker is spawned.
pub static RECONCILIATION_SCAN_IN_PROGRESS: LazyLock<Gauge> = LazyLock::new(|| {
    register_gauge!(
        "robsond_reconciliation_scan_in_progress",
        "Whether an exchange reconciliation scan is currently running (0 or 1)"
    )
    .expect("failed to register robsond_reconciliation_scan_in_progress")
});

/// Unix timestamp of the most recent reconciliation scan attempt.
pub static RECONCILIATION_LAST_ATTEMPT_TIMESTAMP_SECONDS: LazyLock<Gauge> = LazyLock::new(|| {
    register_gauge!(
        "robsond_reconciliation_last_attempt_timestamp_seconds",
        "Unix timestamp of the most recent exchange reconciliation scan attempt"
    )
    .expect("failed to register robsond_reconciliation_last_attempt_timestamp_seconds")
});

/// Unix timestamp of the most recent completed reconciliation scan.
///
/// This gauge is never advanced on a top-level error. Alerting can therefore
/// distinguish a worker that is attempting and failing from one that still
/// completes its top-level account scans. It deliberately does not claim that
/// every best-effort substep succeeded.
pub static RECONCILIATION_LAST_COMPLETED_TIMESTAMP_SECONDS: LazyLock<Gauge> = LazyLock::new(|| {
    register_gauge!(
        "robsond_reconciliation_last_completed_timestamp_seconds",
        "Unix timestamp of the most recent completed exchange reconciliation scan"
    )
    .expect("failed to register robsond_reconciliation_last_completed_timestamp_seconds")
});

/// Symbols the orphan sweep visited only because a leg closed there recently,
/// each one open-orders request (AGENTS.md guardrail on request counts).
pub static RECONCILIATION_CLOSED_SYMBOL_VISITS: LazyLock<Counter> = LazyLock::new(|| {
    register_counter!(
        "robsond_reconciliation_closed_symbol_visits_total",
        "Symbols the orphan sweep visited only because a leg closed there recently"
    )
    .expect("failed to register robsond_reconciliation_closed_symbol_visits_total")
});

/// Metric handles used by one reconciliation worker.
///
/// Production instances clone the registered global collectors. Tests inject
/// unregistered collectors so parallel workers cannot satisfy each other's
/// assertions or overwrite each other's gauges.
#[derive(Clone)]
pub(crate) struct ReconciliationMetrics {
    scans: CounterVec,
    closed_symbol_visits: Counter,
    scan_in_progress: Gauge,
    last_attempt_timestamp_seconds: Gauge,
    last_completed_timestamp_seconds: Gauge,
}

impl ReconciliationMetrics {
    pub(crate) fn global() -> Self {
        Self {
            scans: (*RECONCILIATION_SCANS).clone(),
            closed_symbol_visits: (*RECONCILIATION_CLOSED_SYMBOL_VISITS).clone(),
            scan_in_progress: (*RECONCILIATION_SCAN_IN_PROGRESS).clone(),
            last_attempt_timestamp_seconds: (*RECONCILIATION_LAST_ATTEMPT_TIMESTAMP_SECONDS)
                .clone(),
            last_completed_timestamp_seconds: (*RECONCILIATION_LAST_COMPLETED_TIMESTAMP_SECONDS)
                .clone(),
        }
    }

    pub(crate) fn closed_symbol_visit(&self) {
        self.closed_symbol_visits.inc();
    }

    pub(crate) fn scan_started(&self, timestamp_seconds: i64) {
        self.scan_in_progress.set(1.0);
        self.last_attempt_timestamp_seconds.set(timestamp_seconds as f64);
    }

    pub(crate) fn scan_completed(&self, timestamp_seconds: i64) {
        self.scans.with_label_values(&["completed"]).inc();
        self.last_completed_timestamp_seconds.set(timestamp_seconds as f64);
        self.scan_in_progress.set(0.0);
    }

    pub(crate) fn scan_failed(&self) {
        self.scans.with_label_values(&["error"]).inc();
        self.scan_in_progress.set(0.0);
    }

    #[cfg(test)]
    pub(crate) fn unregistered() -> Self {
        Self {
            scans: CounterVec::new(
                prometheus::Opts::new(
                    "test_reconciliation_scans_total",
                    "Test reconciliation scans by result",
                ),
                &["result"],
            )
            .expect("test reconciliation counter must be valid"),
            closed_symbol_visits: Counter::new(
                "test_reconciliation_closed_symbol_visits_total",
                "Test reconciliation closed-symbol visits",
            )
            .expect("test reconciliation closed-symbol counter must be valid"),
            scan_in_progress: Gauge::new(
                "test_reconciliation_scan_in_progress",
                "Test reconciliation scan in progress",
            )
            .expect("test reconciliation in-progress gauge must be valid"),
            last_attempt_timestamp_seconds: Gauge::new(
                "test_reconciliation_last_attempt_timestamp_seconds",
                "Test reconciliation last attempt timestamp",
            )
            .expect("test reconciliation last-attempt gauge must be valid"),
            last_completed_timestamp_seconds: Gauge::new(
                "test_reconciliation_last_completed_timestamp_seconds",
                "Test reconciliation last completed timestamp",
            )
            .expect("test reconciliation last-completed gauge must be valid"),
        }
    }

    #[cfg(test)]
    pub(crate) fn closed_symbol_visit_count(&self) -> f64 {
        self.closed_symbol_visits.get()
    }

    #[cfg(test)]
    pub(crate) fn completed_count(&self) -> f64 {
        self.scans.with_label_values(&["completed"]).get()
    }

    #[cfg(test)]
    pub(crate) fn error_count(&self) -> f64 {
        self.scans.with_label_values(&["error"]).get()
    }

    #[cfg(test)]
    pub(crate) fn scan_in_progress(&self) -> f64 {
        self.scan_in_progress.get()
    }

    #[cfg(test)]
    pub(crate) fn last_attempt_timestamp_seconds(&self) -> f64 {
        self.last_attempt_timestamp_seconds.get()
    }

    #[cfg(test)]
    pub(crate) fn last_completed_timestamp_seconds(&self) -> f64 {
        self.last_completed_timestamp_seconds.get()
    }
}

/// MonthlyHalt circuit breaker state (0 = normal, 1 = halted).
pub static MONTHLY_HALT_ACTIVE: LazyLock<Gauge> = LazyLock::new(|| {
    register_gauge!(
        "robsond_monthly_halt_active",
        "MonthlyHalt circuit breaker (0=normal, 1=halted)"
    )
    .expect("failed to register robsond_monthly_halt_active")
});

/// ADR-0051 §1 accounting alarm: the current month's persisted budget basis is
/// not positive. Refreshed from `monthly_state` every minute, so a restart does
/// not lose it. MonthlyHalt does not fire on this state, so this is its signal.
pub static MONTHLY_BUDGET_BASIS_INVALID: LazyLock<Gauge> = LazyLock::new(|| {
    register_gauge!(
        "robsond_monthly_budget_basis_invalid",
        "Whether the current month's budget basis is invalid, capital_base <= 0 (0 or 1)"
    )
    .expect("failed to register robsond_monthly_budget_basis_invalid")
});

/// Unix timestamp of the alarm's last successful read of the budget basis. Zero
/// until the first one: `MONTHLY_BUDGET_BASIS_INVALID` also reads 0 then, so
/// this is what tells a process that never read the basis from a valid one.
pub static MONTHLY_BUDGET_BASIS_LAST_READ_TIMESTAMP_SECONDS: LazyLock<Gauge> =
    LazyLock::new(|| {
        register_gauge!(
            "robsond_monthly_budget_basis_last_read_timestamp_seconds",
            "Unix timestamp of the last successful read of the monthly budget basis"
        )
        .expect("failed to register robsond_monthly_budget_basis_last_read_timestamp_seconds")
    });

/// The current month's `MonthBoundaryReset` has not landed: the boundary poll
/// found none and could not append one, for instance because the wallet read
/// failed. Set when each attempt returns, so it normally rises about a minute
/// after 00:00 UTC, later if an attempt is slow, and returns to 0 once the
/// reset lands or is found. 0 from startup. For visibility only: admissions
/// read the reset evidence in `monthly_state` themselves.
pub static MONTH_BOUNDARY_PENDING: LazyLock<Gauge> = LazyLock::new(|| {
    register_gauge!(
        "robsond_month_boundary_pending",
        "Whether the current month's MonthBoundaryReset has not landed yet (0 or 1)"
    )
    .expect("failed to register robsond_month_boundary_pending")
});

/// A balance account's current month owes a boundary snapshot (its certified
/// activation basis is of an earlier month) that is not complete (ADR-0056
/// step 8p-2). Set by each boundary poll that reads the month; absent until
/// the first.
pub static BOUNDARY_SNAPSHOT_PENDING: LazyLock<GaugeVec> = LazyLock::new(|| {
    register_gauge_vec!(
        "robsond_boundary_snapshot_pending",
        "Whether the current month's boundary snapshot is owed and not complete (0 or 1)",
        &["venue"]
    )
    .expect("failed to register robsond_boundary_snapshot_pending")
});

/// Dormant ADR-0051 shadow comparison: net-from-start slots minus HWM slots.
pub static BUDGET_MODEL_SHADOW_SLOTS_DELTA: LazyLock<Gauge> = LazyLock::new(|| {
    register_gauge!(
        "robsond_budget_model_shadow_slots_delta",
        "Net-from-start monthly budget slots minus HWM slots"
    )
    .expect("failed to register robsond_budget_model_shadow_slots_delta")
});

/// Started funding sagas held because no route has a funding surface (ADR-0056
/// §3). Refreshed on every funding worker poll, so it returns to zero.
pub static FUNDING_SAGAS_BLOCKED: LazyLock<IntGauge> = LazyLock::new(|| {
    register_int_gauge!(
        "robsond_funding_sagas_blocked",
        "Started funding sagas no route can progress"
    )
    .expect("failed to register robsond_funding_sagas_blocked")
});

/// Market data mode per feed (0 = WS, 1 = REST fallback) — ADR-0044.
pub static MARKET_DATA_MODE: LazyLock<GaugeVec> = LazyLock::new(|| {
    register_gauge_vec!(
        "robsond_market_data_mode",
        "Market data source mode per feed (0=ws, 1=rest_fallback)",
        &["venue", "symbol"]
    )
    .expect("failed to register robsond_market_data_mode")
});

/// Seconds since the last WS tick per feed — ADR-0044.
pub static MARKET_DATA_SILENT_SECONDS: LazyLock<GaugeVec> = LazyLock::new(|| {
    register_gauge_vec!(
        "robsond_market_data_silent_seconds",
        "Seconds since the last WebSocket tick per feed",
        &["venue", "symbol"]
    )
    .expect("failed to register robsond_market_data_silent_seconds")
});

/// REST fallback price polls per symbol, by outcome — ADR-0044 request
/// budget telemetry.
pub static MARKET_DATA_FALLBACK_POLLS: LazyLock<CounterVec> = LazyLock::new(|| {
    register_counter_vec!(
        "robsond_market_data_fallback_polls_total",
        "REST fallback price polls by outcome",
        &["venue", "symbol", "outcome"] // outcome: ok, error
    )
    .expect("failed to register robsond_market_data_fallback_polls_total")
});

/// Failed WebSocket attempts per feed, endpoint, and failure reason.
pub static MARKET_DATA_WS_FAILURES: LazyLock<CounterVec> = LazyLock::new(|| {
    register_counter_vec!(
        "robsond_market_data_ws_failures_total",
        "Failed market-data WebSocket attempts by endpoint and reason",
        &["venue", "symbol", "endpoint", "reason"]
    )
    .expect("failed to register robsond_market_data_ws_failures_total")
});

/// Currently connected SSE clients on `/events`.
///
/// Incremented when a client stream opens and decremented when it ends. A
/// dead or dropped SSE stream must never read as a live one — silence must be
/// visible — so the decrement is wired through [`SseConnectionGuard`].
pub static SSE_CONNECTIONS: LazyLock<Gauge> = LazyLock::new(|| {
    register_gauge!("robsond_sse_connections", "Currently connected SSE clients on /events")
        .expect("failed to register robsond_sse_connections")
});

/// Public SSE events sent over `/events`, labelled by the public event type
/// name (e.g. `position.changed`). Heartbeat keep-alive comments are emitted
/// by axum's `KeepAlive` layer and are intentionally NOT counted here.
pub static SSE_EVENTS: LazyLock<CounterVec> = LazyLock::new(|| {
    register_counter_vec!("robsond_sse_events_total", "Public SSE events sent by event type", &[
        "type"
    ])
    .expect("failed to register robsond_sse_events_total")
});

/// SSE stream terminations on `/events` — bumped whether the client
/// disconnects or the stream ends normally.
pub static SSE_DISCONNECTS: LazyLock<Counter> = LazyLock::new(|| {
    register_counter!("robsond_sse_disconnects_total", "SSE stream terminations on /events")
        .expect("failed to register robsond_sse_disconnects_total")
});

/// RAII guard for a single SSE client connection on `/events`.
///
/// Increments [`SSE_CONNECTIONS`] on creation and, on drop, decrements it and
/// bumps [`SSE_DISCONNECTS`]. The guard lives inside the SSE stream's state
/// machine, so dropping it — whether the stream ends normally or the client
/// disconnects mid-await, dropping the response future — always releases the
/// connection slot.
pub(crate) struct SseConnectionGuard<'a> {
    connections: &'a Gauge,
    disconnects: &'a Counter,
}

impl SseConnectionGuard<'static> {
    /// Bind a guard to the global SSE metrics — used by the live `/events`
    /// handler.
    pub(crate) fn new() -> Self {
        SseConnectionGuard::instrumented(&*SSE_CONNECTIONS, &*SSE_DISCONNECTS)
    }
}

impl<'a> SseConnectionGuard<'a> {
    /// Bind a guard to explicit metrics. Exposed for unit tests so they can
    /// run in isolation against unregistered metrics instead of mutating the
    /// shared global registry.
    fn instrumented(connections: &'a Gauge, disconnects: &'a Counter) -> Self {
        connections.inc();
        Self { connections, disconnects }
    }
}

impl Drop for SseConnectionGuard<'_> {
    fn drop(&mut self) {
        self.connections.dec();
        self.disconnects.inc();
    }
}

/// Render all registered metrics in Prometheus exposition format.
pub fn render() -> String {
    prometheus::TextEncoder::new()
        .encode_to_string(&prometheus::default_registry().gather())
        .expect("failed to encode metrics")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The alert rules in rbx-infra match these exact names.
    #[test]
    fn budget_basis_metrics_keep_the_names_the_alert_rules_select() {
        LazyLock::force(&MONTHLY_BUDGET_BASIS_INVALID);
        LazyLock::force(&MONTHLY_BUDGET_BASIS_LAST_READ_TIMESTAMP_SECONDS);

        let rendered = render();
        assert!(rendered.contains("robsond_monthly_budget_basis_invalid"));
        assert!(rendered.contains("robsond_monthly_budget_basis_last_read_timestamp_seconds"));
    }

    #[test]
    fn the_month_boundary_gauge_is_exported() {
        LazyLock::force(&MONTH_BOUNDARY_PENDING);

        assert!(render().contains("robsond_month_boundary_pending "));
    }

    #[test]
    fn the_journal_gauges_are_exported() {
        observe_order_journal(&robson_exec::order_journal::OrderJournal::unpersisted());

        let rendered = render();
        assert!(rendered.contains("robsond_journal_latch 0"), "{rendered}");
        assert!(rendered.contains("robsond_journal_retry_set_depth 0"), "{rendered}");
        assert!(rendered.contains("robsond_journal_non_reuse_ids_lost 0"), "{rendered}");
        assert!(rendered.contains("robsond_journal_statements "), "{rendered}");
        assert!(rendered.contains("robsond_journal_operation_statements_max "), "{rendered}");
        assert!(
            rendered.contains("robsond_journal_operations_over_statement_bound "),
            "{rendered}"
        );
    }

    /// The fence's gauges export every reason from the first observation, so
    /// an alert on absence means a missing daemon (ADR-0056 step 7, PR F); and
    /// the stale-stop gauge and the ownership counters export from startup.
    #[test]
    fn the_fence_gauges_export_every_reason() {
        init_operation_gate_metrics();
        observe_fence(&robson_exec::order_journal::OrderJournal::unpersisted());

        let rendered = render();
        for reason in robson_exec::gate::IncidentReason::ALL {
            let label = format!("{{reason=\"{}\"}}", reason.as_str());
            for metric in [
                "robsond_admission_fence_closed",
                "robsond_recovery_incidents_open",
            ] {
                assert!(rendered.contains(&format!("{metric}{label}")), "{metric}{label}");
            }
        }
        assert!(rendered.contains("robsond_admission_fence_closed{reason=\"unknown\"}"));
        assert!(rendered.contains("robsond_insurance_stop_stale_positions "), "{rendered}");
        assert!(rendered.contains("robsond_orphan_cancel_owned_total "), "{rendered}");
        assert!(rendered.contains("robsond_untracked_close_deferred_total "), "{rendered}");
        assert!(rendered.contains("robsond_entry_refused_ownership_total "), "{rendered}");
    }

    #[test]
    fn the_suspended_stream_gauge_exports_both_kinds() {
        // Other tests' managers publish to the same gauge, so only the series
        // are asserted here, not their values.
        observe_streams_suspended(0, 0);

        let rendered = render();
        assert!(rendered.contains("robsond_streams_suspended{kind=\"position\"} "), "{rendered}");
        assert!(rendered.contains("robsond_streams_suspended{kind=\"system\"} "), "{rendered}");
    }

    #[test]
    fn detector_rearm_counter_exports_every_flow_from_startup() {
        init_detector_rearms_after_failure();

        let rendered = render();
        for flow in ["signal", "approval", "approval_expiry"] {
            assert!(
                rendered.contains(&format!(
                    "robsond_detector_rearms_after_failure_total{{flow=\"{flow}\"}}"
                )),
                "{flow}"
            );
        }
    }

    #[test]
    fn reconciliation_metric_family_is_registered() {
        let metrics = ReconciliationMetrics::global();
        metrics.scans.with_label_values(&["completed"]);
        metrics.scans.with_label_values(&["error"]);

        let rendered = render();
        assert!(rendered.contains("robsond_reconciliation_scans_total"));
        assert!(rendered.contains("robsond_reconciliation_scan_in_progress"));
        assert!(rendered.contains("robsond_reconciliation_last_attempt_timestamp_seconds"));
        assert!(rendered.contains("robsond_reconciliation_last_completed_timestamp_seconds"));
    }

    #[test]
    fn sse_connection_guard_increments_on_create_decrements_on_drop() {
        // Isolated, unregistered metrics so parallel tests touching the global
        // SSE counters cannot perturb these assertions.
        let connections = Gauge::new("test_sse_connections", "test").unwrap();
        let disconnects = Counter::new("test_sse_disconnects", "test").unwrap();

        assert_eq!(connections.get(), 0.0);
        assert_eq!(disconnects.get(), 0.0);

        {
            let _guard = SseConnectionGuard::instrumented(&connections, &disconnects);
            // While the guard is live, exactly one connection is open and no
            // disconnect has been recorded.
            assert_eq!(connections.get(), 1.0);
            assert_eq!(disconnects.get(), 0.0);
        }

        // Dropping the guard releases the slot and records the disconnect —
        // the property that makes client-disconnect accounting robust.
        assert_eq!(connections.get(), 0.0);
        assert_eq!(disconnects.get(), 1.0);
    }
}
