//! Operation permits and the stop phases (ADR-0056 step 7, PR S).
//!
//! Every operation that can mutate the venue runs under a permit, taken at its
//! entry, before any mutation and before the manager lock, and held in a
//! task-local scope for the whole operation: its result handling and its
//! protective follow-ups included. A nested operation runs under the permit it
//! is reached from and never takes another. A permit must be completed; one
//! dropped without completion, its future cancelled or panicked, counts as an
//! aborted operation and sets the journal latch.
//!
//! Permits come from three classes of slots, so ordinary API load can never
//! take the capacity of a close, `/panic` or an internal loop:
//!
//! | Class | Slots | Refused from |
//! |---|---|---|
//! | Internal, one reserved each: main loop, reconciliation scan, funding poll, startup | 4 | `Closing` |
//! | Protective API: cancel or close, `/panic`, MonthlyHalt, `/reconcile-close` | 8 | `Closing` |
//! | Ordinary API: arm, signal, approval, funding execute, spot USDT recovery | 16 | `Draining` |
//!
//! A class that is full refuses at once. Slots guarantee allocation, not
//! latency: holders still queue on the manager lock.
//!
//! **The choke point.** Every signed venue mutation calls
//! [`OperationGate::mutation`]. With a permit it is allowed in every phase.
//! Without one it is allowed only while `Open`, and it is counted and sets the
//! latch; from `Draining` on it is refused.
//!
//! **The fence (PR F, design §2.7).** The gate also holds the admission
//! fence, the generation and the open incidents. Whatever the daemon cannot
//! explain is recorded as an occurrence, in one critical section under this
//! mutex at the moment it is known and before any await: the fence closes, the
//! generation moves, the incident of its reason is opened or counted, and its
//! durable upsert waits in `persistence_pending` (the journal's retry loop
//! writes it). Protection never waits for that write. An entry is refused at
//! its send while the fence is closed, and the three admission sites refuse
//! too. Only an operator's audited release ([`OperationGate::release_through`],
//! reached from the journal's release) opens it again, and only when nothing
//! moved the generation meanwhile.
//!
//! **The orphan-cancel veto (PR F, design §2.9).** An `ins-` order is never
//! cancelled by the orphan sweep while an incident is open, the fence closed
//! or the latch set. The sweep checks before each cancel's journal write, and
//! the binding check is here, at the transport's handoff: a mutation made in an
//! orphan sweep's cancel ([`orphan_sweep_cancel`]) re-checks under this mutex,
//! after the cancel's journal await, and is refused, nothing sent, while the
//! veto holds. Ordinary protective follow-ups are not subject to it.
//!
//! The gate's mutex is a sync leaf, never held across an await. Lock order
//! (design §2.10): the manager lock, a stream's lock, this gate, the journal's
//! memory. The journal takes its memory under the gate wherever it records an
//! occurrence, and so does the send start.

use std::{
    collections::BTreeMap,
    fmt,
    future::Future,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard, OnceLock,
    },
};

use chrono::{DateTime, Utc};
use tokio::{sync::Notify, time::Instant};
use tracing::{error, warn};

use crate::order_journal::{self, OPERATIONS_CAPACITY};

mod pending_execution;
pub use pending_execution::PendingEvidence;
#[cfg(feature = "crash-points")]
pub use pending_execution::{
    PendingExecutionEvidence, PendingExecutionOwner, PendingExecutionRegistration,
    PendingExecutionTicket,
};

/// Ordinary API operations at once.
pub const ORDINARY_API_SLOTS: u32 = 16;
/// Protective API operations at once; ordinary ones never take these.
pub const PROTECTIVE_API_SLOTS: u32 = 8;
/// One reserved slot per internal loop.
pub const INTERNAL_SLOTS: u32 = 4;
/// Every slot. The operation registry holds one entry per permit, and keeps
/// the rest of its capacity for operations without one.
pub const ALLOCATED_SLOTS: u32 = ORDINARY_API_SLOTS + PROTECTIVE_API_SLOTS + INTERNAL_SLOTS;

const _: () = assert!(ALLOCATED_SLOTS as usize <= OPERATIONS_CAPACITY);

/// Where the daemon is in its life. Only ever moves forward.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Phase {
    #[default]
    Open,
    /// Ordinary API operations are refused; everything else continues.
    Draining,
    /// Every new operation is refused; those holding a permit finish.
    Closing,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Draining => "draining",
            Self::Closing => "closing",
        }
    }
}

/// The internal loops, each with its reserved slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InternalSlot {
    MainLoop,
    ReconciliationScan,
    FundingPoll,
    Startup,
}

impl InternalSlot {
    fn index(self) -> usize {
        match self {
            Self::MainLoop => 0,
            Self::ReconciliationScan => 1,
            Self::FundingPoll => 2,
            Self::Startup => 3,
        }
    }
}

/// The slot class a permit takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SlotClass {
    Internal(InternalSlot),
    Ordinary,
    Protective,
}

impl SlotClass {
    pub fn label(self) -> &'static str {
        match self {
            Self::Internal(_) => "internal",
            Self::Ordinary => "ordinary",
            Self::Protective => "protective",
        }
    }

    /// The first phase that refuses this class.
    fn refused_from(self) -> Phase {
        match self {
            Self::Ordinary => Phase::Draining,
            Self::Internal(_) | Self::Protective => Phase::Closing,
        }
    }
}

/// What a permit was taken for: one per row of the design's scope table
/// (§2.6). The kind decides the class, so the table lives here once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OperationKind {
    /// One main-loop event.
    MainLoop,
    /// One reconciliation scan, the startup scan aside.
    ReconciliationScan,
    /// One funding worker poll.
    FundingPoll,
    /// The startup phase: stale gate, startup scan, startup recovery.
    Startup,
    /// The manager's own signal listener, which only tests start. It plays the
    /// main loop's part and takes its slot.
    SignalListener,
    /// `POST /positions`; an `Immediate` arm enters under it.
    Arm,
    /// `POST /positions/:id/signal`.
    Signal,
    /// `POST /queries/:id/approve`.
    Approve,
    /// `POST /funding/execute`.
    FundingExecute,
    /// `POST /funding/recover-spot-usdt-to-futures`, when it executes.
    RecoverSpotUsdt,
    /// `DELETE /positions/:id`.
    CancelOrClose,
    /// `POST /panic`.
    Panic,
    /// `POST /monthly-halt`.
    MonthlyHalt,
    /// `POST /reconcile-close`; MonthlyHalt and `/panic` are reachable under
    /// it.
    ReconcileClose,
}

impl OperationKind {
    pub fn class(self) -> SlotClass {
        match self {
            Self::MainLoop | Self::SignalListener => SlotClass::Internal(InternalSlot::MainLoop),
            Self::ReconciliationScan => SlotClass::Internal(InternalSlot::ReconciliationScan),
            Self::FundingPoll => SlotClass::Internal(InternalSlot::FundingPoll),
            Self::Startup => SlotClass::Internal(InternalSlot::Startup),
            Self::Arm
            | Self::Signal
            | Self::Approve
            | Self::FundingExecute
            | Self::RecoverSpotUsdt => SlotClass::Ordinary,
            Self::CancelOrClose | Self::Panic | Self::MonthlyHalt | Self::ReconcileClose => {
                SlotClass::Protective
            },
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::MainLoop => "main_loop",
            Self::ReconciliationScan => "reconciliation_scan",
            Self::FundingPoll => "funding_poll",
            Self::Startup => "startup",
            Self::SignalListener => "signal_listener",
            Self::Arm => "arm",
            Self::Signal => "signal",
            Self::Approve => "approve",
            Self::FundingExecute => "funding_execute",
            Self::RecoverSpotUsdt => "recover_spot_usdt",
            Self::CancelOrClose => "cancel_or_close",
            Self::Panic => "panic",
            Self::MonthlyHalt => "monthly_halt",
            Self::ReconcileClose => "reconcile_close",
        }
    }
}

/// Why the admission fence closed: the reasons of `recovery_incidents`
/// (design §2.7). At most one incident of each is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum IncidentReason {
    /// The previous process did not stop clean at `marker_version` 2.
    UncleanStart,
    /// An intent's outcome is uncertain: it may have reached the venue.
    UncertainOutcome,
    /// A bounded send went out without its journal row.
    UnlandedSend,
    /// Journal history was discarded, or a row conflicted on retry.
    PersistenceFailure,
    /// A venue mutation ran without an operation permit.
    UnpermittedMutation,
    /// An event-log stream was suspended.
    StreamSuspended,
    /// An operation was dropped before it completed.
    OperationAborted,
    /// The generation counter of this epoch ran out.
    GenerationExhausted,
    /// A qualified balance scan found a conflict to fence and page (8k-1 B):
    /// held until the typed balance release (8k-4), never the F release.
    VenueDiscrepancy,
}

impl IncidentReason {
    pub const ALL: [Self; 9] = [
        Self::UncleanStart,
        Self::UncertainOutcome,
        Self::UnlandedSend,
        Self::PersistenceFailure,
        Self::UnpermittedMutation,
        Self::StreamSuspended,
        Self::OperationAborted,
        Self::GenerationExhausted,
        Self::VenueDiscrepancy,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::UncleanStart => "unclean_start",
            Self::UncertainOutcome => "uncertain_outcome",
            Self::UnlandedSend => "unlanded_send",
            Self::PersistenceFailure => "persistence_failure",
            Self::UnpermittedMutation => "unpermitted_mutation",
            Self::StreamSuspended => "stream_suspended",
            Self::OperationAborted => "operation_aborted",
            Self::GenerationExhausted => "generation_exhausted",
            Self::VenueDiscrepancy => "venue_discrepancy",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|reason| reason.as_str() == text)
    }

    /// A latch-class reason sets the journal latch, which only a restart
    /// clears, so its release waits for the next process. `venue_discrepancy`,
    /// of migration 38's reason set, is nonlatching (8h2a plan): its release
    /// is refused in every process instead.
    pub fn latches(self) -> bool {
        !matches!(self, Self::UncleanStart | Self::UncertainOutcome | Self::VenueDiscrepancy)
    }

    /// Whether only the typed balance release (8k-4) may release it: the F
    /// release refuses while one is open, in every process (8k-1 B, R2).
    pub fn awaits_balance_release(self) -> bool {
        matches!(self, Self::VenueDiscrepancy)
    }
}

/// An open incident: the occurrences of one reason since it was last released.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Incident {
    pub reason: IncidentReason,
    pub first_at: DateTime<Utc>,
    pub last_at: DateTime<Utc>,
    pub count: i64,
    pub first_generation: i64,
    pub last_generation: i64,
}

/// What recording one occurrence did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Occurrence {
    pub reason: IncidentReason,
    /// The generation it was recorded at.
    pub generation: i64,
    /// Whether it opened its reason's incident, rather than counting it again.
    pub opened: bool,
    /// Whether it took the last generation of this epoch.
    pub exhausted: bool,
}

impl Occurrence {
    /// Log it, outside every lock.
    pub fn log(&self) {
        let (reason, generation) = (self.reason.as_str(), self.generation);
        if self.opened {
            error!(reason, generation, "Incident opened; admissions are fenced until a release");
        } else {
            warn!(reason, generation, "Incident occurred again; the fence stays closed");
        }
        if self.exhausted {
            error!(generation, "Generation exhausted; latch set, fenced until a restart");
        }
    }
}

/// The generation counter's ceiling within one epoch: `n` stays below
/// `2^32 − 1`, and reaching it is itself an occurrence (design §2.7).
pub const GENERATION_COUNTER_LIMIT: u32 = u32::MAX;

/// What a start recorded about its epoch, for the pending list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EpochView {
    pub epoch_seq: i64,
    /// Why the start was unclean; `None` when its predecessor stopped clean.
    pub unclean_reason: Option<&'static str>,
}

#[derive(Debug)]
struct OpenIncident {
    incident: Incident,
    origin: Option<crate::observation::Origin>,
    /// Bumped by every occurrence; the durable upsert is pending while it is
    /// ahead of `landed`.
    version: u64,
    landed: u64,
}

/// Why no permit was given. Nothing was done either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermitRefusal {
    /// The class has no free slot.
    Busy(SlotClass),
    /// The daemon is stopping and refuses this class.
    Stopping(Phase),
}

impl fmt::Display for PermitRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy(class) => write!(f, "busy: every {} slot is taken", class.label()),
            Self::Stopping(phase) => write!(f, "stopping: refused while {}", phase.as_str()),
        }
    }
}

impl std::error::Error for PermitRefusal {}

/// A venue mutation refused at the choke point. Nothing was sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationRefused {
    /// No permit, and the daemon is stopping.
    Stopping(Phase),
    /// An orphan sweep's cancel while the veto holds (design §2.9).
    OrphanCancelWithheld,
    /// A read-only process: every mutation, permit or not (PS-1).
    ReadOnly(ReadOnlyReason),
}

/// Why a process refuses every venue mutation (PS, production non-trading
/// Spot start). Fixed before the epoch; only its reason can change after it
/// (8m-6's mode labels), and nothing in 5a lifts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadOnlyReason {
    NonTrading,
    Cutover,
    PreActivation,
    UidMismatch,
}

impl ReadOnlyReason {
    /// The label, in declaration order (one per variant).
    pub fn as_str(self) -> &'static str {
        ["non_trading", "cutover", "pre_activation", "uid_mismatch"][self as usize]
    }
}

/// The refusal was asked for after the epoch began: it stays as it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EpochAlreadyBegun;

impl fmt::Display for MutationRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stopping(phase) => {
                write!(f, "venue mutation without a permit refused while {}", phase.as_str())
            },
            Self::OrphanCancelWithheld => write!(
                f,
                "orphan-sweep cancel withheld: an incident is open, the fence closed or the latch set"
            ),
            Self::ReadOnly(reason) => {
                write!(f, "venue mutation refused: read-only process ({})", reason.as_str())
            },
        }
    }
}

/// One orphan sweep's cancel, as its transport handoff saw it.
#[derive(Debug, Default)]
pub struct OrphanSweepCancel {
    withheld: AtomicBool,
    passed: AtomicBool,
}

impl OrphanSweepCancel {
    /// Whether the handoff refused a mutation under the veto.
    pub fn withheld(&self) -> bool {
        self.withheld.load(Ordering::SeqCst)
    }

    /// Whether a mutation of it passed the handoff: it may have left.
    pub fn passed(&self) -> bool {
        self.passed.load(Ordering::SeqCst)
    }
}

tokio::task_local! {
    static ORPHAN_SWEEP_CANCEL: Arc<OrphanSweepCancel>;
}

/// Run `cancel` as one orphan sweep's cancel: every venue mutation it makes is
/// re-checked against the veto at the choke point (design §2.9).
pub async fn orphan_sweep_cancel<F: Future>(
    context: Arc<OrphanSweepCancel>,
    cancel: F,
) -> F::Output {
    ORPHAN_SWEEP_CANCEL.scope(context, cancel).await
}

impl std::error::Error for MutationRefused {}

/// Told of what the gate counts, so the daemon can export it.
pub trait GateObserver: Send + Sync {
    fn unpermitted_mutation(&self);
    fn operation_aborted(&self, kind: OperationKind);
    /// An entry refused at its send because a sweep's close held its key
    /// (ADR-0056 step 7, PR O).
    fn entry_refused_ownership(&self) {}
    /// A mutation refused by a read-only process (PS-1).
    fn mutation_refused(&self, _reason: ReadOnlyReason) {}
}

/// The gate's counters at one instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GateSnapshot {
    pub phase: Phase,
    pub fenced: bool,
    /// The current generation: `epoch_seq << 32 | n`.
    pub generation: i64,
    pub open_incidents: u32,
    /// Incidents whose durable upsert has not landed.
    pub incidents_persisting: u32,
    pub permits: u32,
    pub ordinary: u32,
    pub protective: u32,
    pub internal: u32,
    pub sends_started: u64,
    pub aborted: u64,
    pub unpermitted: u64,
    pub busy_ordinary: u64,
    pub busy_protective: u64,
    /// Orphan-sweep cancels that passed the veto at their handoff.
    pub orphan_cancels_passed: u64,
    /// Those the veto refused there.
    pub orphan_cancels_withheld: u64,
    /// Entries refused at their send while a sweep's close held their key.
    pub entries_refused_ownership: u64,
}

#[derive(Debug)]
pub(crate) struct GateState {
    phase: Phase,
    /// The admission fence: closed by any occurrence, opened only by a
    /// release that found the generation unmoved.
    fenced: bool,
    /// The journal's latch, set with every latch-class occurrence.
    latch: Arc<AtomicBool>,
    /// The high half of the generation, from the process epoch.
    epoch_seq: i64,
    epoch: Option<EpochView>,
    /// Set before the epoch on a read-only process and never cleared (PS-1).
    read_only: Option<ReadOnlyReason>,
    /// The low half, `n`, bumped by every occurrence.
    counter: u32,
    incidents: BTreeMap<IncidentReason, OpenIncident>,
    permits: u32,
    ordinary: u32,
    protective: u32,
    internal: [bool; INTERNAL_SLOTS as usize],
    sends_started: u64,
    aborted: u64,
    unpermitted: u64,
    busy_ordinary: u64,
    busy_protective: u64,
    orphan_cancels_passed: u64,
    orphan_cancels_withheld: u64,
    entries_refused_ownership: u64,
    /// The invalidity generation (ADR-0056 step 8l-2, v16 §3.7.3 R5-1): moved
    /// by every occurrence and every pending-evidence rise, never by a fall or
    /// a release. The incident generation is not reused: a rise must not close
    /// the fence. Per process, from 0: a capture never outlives its epoch.
    invalidity: u64,
    /// The pending-evidence slot, `None` until a receiver binds it; never
    /// part of the snapshot.
    pending_execution: Option<pending_execution::PendingExecutionSlot>,
}

/// The marks a cash observation, a snapshot or an entry authorization
/// captures and checks again (ADR-0056 step 8l-2): read together, under the
/// gate mutex.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidityMarks {
    pub generation: u64,
    pub pending: PendingEvidence,
}

/// Why the cutover completion's gate check refused (ADR-0056 step 8m-5b).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CertificateGateRefusal {
    /// The generation is not the one completion read with.
    Moved,
    /// The journal's latch is set.
    Latched,
    /// An incident is open in this process's memory.
    Incident,
    /// Venue evidence is registered and unacknowledged.
    Pending,
}

impl GateState {
    fn new(latch: Arc<AtomicBool>) -> Self {
        Self {
            phase: Phase::Open,
            fenced: false,
            latch,
            epoch_seq: 0,
            epoch: None,
            read_only: None,
            counter: 0,
            incidents: BTreeMap::new(),
            permits: 0,
            ordinary: 0,
            protective: 0,
            internal: [false; INTERNAL_SLOTS as usize],
            sends_started: 0,
            aborted: 0,
            unpermitted: 0,
            busy_ordinary: 0,
            busy_protective: 0,
            orphan_cancels_passed: 0,
            orphan_cancels_withheld: 0,
            entries_refused_ownership: 0,
            invalidity: 0,
            pending_execution: None,
        }
    }

    /// Move the invalidity generation; the caller holds the gate mutex. 2^64
    /// moves cannot happen in one process, so wrapping never returns a value
    /// a capture still holds.
    fn invalidate(&mut self) {
        self.invalidity = self.invalidity.wrapping_add(1);
    }

    /// The invalidity marks, read in the caller's critical section (8l-7b's
    /// entry authorization checks them with its ticket).
    pub(crate) fn marks(&self) -> InvalidityMarks {
        InvalidityMarks {
            generation: self.invalidity,
            pending: self.pending_evidence(),
        }
    }

    /// Whether an entry may start its send now. Anything else may in every
    /// phase.
    pub(crate) fn entry_send_allowed(&self) -> bool {
        self.phase == Phase::Open && !self.fenced
    }

    pub(crate) fn phase(&self) -> Phase {
        self.phase
    }

    pub(crate) fn fenced(&self) -> bool {
        self.fenced
    }

    pub(crate) fn send_started(&mut self) {
        self.sends_started += 1;
    }

    pub(crate) fn entry_refused_ownership(&mut self) {
        self.entries_refused_ownership += 1;
    }

    /// `epoch_seq << 32 | n`, a signed value ordered numerically and
    /// monotonic across epochs through the strict epoch insert.
    pub(crate) fn generation(&self) -> i64 {
        (self.epoch_seq << 32) | i64::from(self.counter)
    }

    /// Record one occurrence (design §2.7): the latch first for a
    /// latch-class reason, then the fence, the generation and the incident,
    /// whose upsert is now pending. The caller holds the gate's mutex from the
    /// moment the occurrence is known and logs only after releasing it.
    pub(crate) fn occur(&mut self, reason: IncidentReason) -> Occurrence {
        if reason.latches() {
            self.latch.store(true, Ordering::SeqCst);
        }
        self.fenced = true;
        self.invalidate();
        let exhausted = self.counter < GENERATION_COUNTER_LIMIT && {
            self.counter += 1;
            self.counter == GENERATION_COUNTER_LIMIT
        };
        let generation = self.generation();
        let now = Utc::now();
        let opened = self.note(reason, generation, now);
        if exhausted {
            // No generation is left to move: nothing can show a release that
            // the fence stayed closed, so it stays closed until a restart.
            self.latch.store(true, Ordering::SeqCst);
            self.note(IncidentReason::GenerationExhausted, generation, now);
        }
        Occurrence { reason, generation, opened, exhausted }
    }

    /// Open `reason`'s incident or count it again. Whether it opened.
    fn note(&mut self, reason: IncidentReason, generation: i64, at: DateTime<Utc>) -> bool {
        match self.incidents.get_mut(&reason) {
            Some(open) => {
                if open.version == open.landed {
                    open.origin = crate::observation::Origin::measured();
                } else {
                    crate::observation::Origin::merge(
                        &mut open.origin,
                        crate::observation::Origin::measured(),
                    );
                }
                let incident = &mut open.incident;
                incident.last_at = incident.last_at.max(at);
                incident.count += 1;
                incident.last_generation = incident.last_generation.max(generation);
                open.version += 1;
                false
            },
            None => {
                self.incidents.insert(reason, OpenIncident {
                    incident: Incident {
                        reason,
                        first_at: at,
                        last_at: at,
                        count: 1,
                        first_generation: generation,
                        last_generation: generation,
                    },
                    origin: crate::observation::Origin::measured(),
                    version: 1,
                    landed: 0,
                });
                true
            },
        }
    }

    /// Set `n`, for a test that needs the end of an epoch's generations.
    #[cfg(test)]
    pub(crate) fn set_counter(&mut self, counter: u32) {
        self.counter = counter;
    }

    /// Incidents whose upsert has not landed: entries of
    /// `persistence_pending`, at most one per reason.
    pub(crate) fn incidents_persisting(&self) -> usize {
        self.incidents.values().filter(|open| open.version > open.landed).count()
    }

    /// The upserts to write, each with the version it carries.
    pub(crate) fn incidents_to_write(&self) -> Vec<(Incident, u64)> {
        self.incidents
            .values()
            .filter(|open| open.version > open.landed)
            .map(|open| (open.incident.clone(), open.version))
            .collect()
    }

    pub(crate) fn incident_origin(
        &self,
        reason: IncidentReason,
    ) -> Option<crate::observation::Origin> {
        self.incidents.get(&reason).and_then(|open| open.origin.clone())
    }

    /// The upsert carrying `version` of `reason`'s incident landed.
    pub(crate) fn incident_landed(&mut self, reason: IncidentReason, version: u64) {
        if let Some(open) = self.incidents.get_mut(&reason) {
            open.landed = open.landed.max(version);
            if open.landed == open.version {
                open.origin = None;
            }
        }
    }

    /// Whether an open incident waits for the typed balance release.
    pub(crate) fn awaits_balance_release(&self) -> bool {
        self.incidents.keys().any(|reason| reason.awaits_balance_release())
    }

    /// Whether the orphan sweep may not cancel an `ins-` order now (design
    /// §2.9): an incident is open, the fence is closed or the latch is set.
    pub(crate) fn vetoes_orphan_cancel(&self) -> bool {
        self.fenced || !self.incidents.is_empty() || self.latch.load(Ordering::SeqCst)
    }
}

/// The permit gate. One per journal, shared with the venue's transport.
pub struct OperationGate {
    state: Mutex<GateState>,
    /// The journal's latch.
    latch: Arc<AtomicBool>,
    /// Woken when the last permit is released.
    drained: Notify,
    observer: OnceLock<Arc<dyn GateObserver>>,
}

impl fmt::Debug for OperationGate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OperationGate").field("state", &*self.lock()).finish()
    }
}

thread_local! {
    /// Leaf locks under the gate this thread holds (ADR-0056 step 8l-8a1):
    /// the gate's mutex is never taken under one. Leaves are sync and never
    /// held across an await, so a thread-local count is exact.
    #[cfg(debug_assertions)]
    static LEAF_HELD: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

fn leaf_held() -> bool {
    #[cfg(debug_assertions)]
    {
        LEAF_HELD.with(|held| held.get() > 0)
    }
    #[cfg(not(debug_assertions))]
    {
        false
    }
}

/// Held beside a leaf lock taken inside the gate's critical section (the
/// daemon's stream-suspension table, 8l-8a1): in debug builds it counts
/// itself so the gate asserts the order gate → leaf, never the reverse.
#[must_use]
pub struct GateLeaf(());

impl GateLeaf {
    pub fn hold() -> Self {
        #[cfg(debug_assertions)]
        LEAF_HELD.with(|held| held.set(held.get() + 1));
        Self(())
    }
}

impl Drop for GateLeaf {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        LEAF_HELD.with(|held| held.set(held.get() - 1));
    }
}

impl OperationGate {
    pub(crate) fn new(latch: Arc<AtomicBool>) -> Self {
        Self {
            state: Mutex::new(GateState::new(Arc::clone(&latch))),
            latch,
            drained: Notify::new(),
            observer: OnceLock::new(),
        }
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, GateState> {
        // Lock order (v16 §3.16): accounting row, gate, journal memory. A
        // gate taken under journal memory could invert it (8l-7).
        debug_assert!(
            !crate::order_journal::journal_memory_held(),
            "lock order: the gate's mutex taken while holding a journal's memory"
        );
        debug_assert!(
            !leaf_held(),
            "lock order: the gate's mutex taken while holding a leaf under it"
        );
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Run `register` in the gate's critical section and, when it reports a
    /// registration, move the invalidity generation in that same section
    /// (ADR-0056 step 8l-8a1, v16 §3.7.3 memory-first invalidity): a stream
    /// suspended in memory and its generation move are one event, so no
    /// reader holding the mutex sees one without the other. `register` takes
    /// only leaf locks ([`GateLeaf`]) and never awaits.
    pub fn register_in(&self, register: impl FnOnce() -> bool) -> bool {
        let mut state = self.lock();
        let registered = register();
        if registered {
            state.invalidate();
        }
        registered
    }

    /// Run `read` in the gate's critical section with the invalidity marks
    /// (8l-8a2's snapshot capture and re-check): what `read` observes under
    /// leaf locks is ordered against every [`register_in`](Self::register_in).
    pub fn with_marks<T>(&self, read: impl FnOnce(InvalidityMarks) -> T) -> T {
        let state = self.lock();
        read(InvalidityMarks {
            generation: state.invalidity,
            pending: state.pending_evidence(),
        })
    }

    /// Export what the gate counts through `observer`; the first one stays.
    pub fn set_observer(&self, observer: Arc<dyn GateObserver>) {
        let _ = self.observer.set(observer);
    }

    pub fn phase(&self) -> Phase {
        self.lock().phase
    }

    pub fn snapshot(&self) -> GateSnapshot {
        let state = self.lock();
        GateSnapshot {
            phase: state.phase,
            fenced: state.fenced,
            generation: state.generation(),
            open_incidents: state.incidents.len() as u32,
            incidents_persisting: state.incidents_persisting() as u32,
            permits: state.permits,
            ordinary: state.ordinary,
            protective: state.protective,
            internal: state.internal.iter().filter(|held| **held).count() as u32,
            sends_started: state.sends_started,
            aborted: state.aborted,
            unpermitted: state.unpermitted,
            busy_ordinary: state.busy_ordinary,
            busy_protective: state.busy_protective,
            orphan_cancels_passed: state.orphan_cancels_passed,
            orphan_cancels_withheld: state.orphan_cancels_withheld,
            entries_refused_ownership: state.entries_refused_ownership,
        }
    }

    /// Whether the admission fence is closed.
    pub fn fenced(&self) -> bool {
        self.lock().fenced
    }

    /// The current generation, which a release must quote.
    pub fn generation(&self) -> i64 {
        self.lock().generation()
    }

    /// The invalidity generation and the pending evidence, read together
    /// under the mutex (ADR-0056 step 8l-2). No production caller yet: the
    /// cash writer (8l-3), the snapshot (8l-8) and the entry authorization
    /// (8l-7) capture them and check them again.
    pub fn invalidity_marks(&self) -> InvalidityMarks {
        let state = self.lock();
        InvalidityMarks {
            generation: state.invalidity,
            pending: state.pending_evidence(),
        }
    }

    /// The pending evidence alone; see [`PendingEvidence`].
    pub fn pending_evidence(&self) -> PendingEvidence {
        self.lock().pending_evidence()
    }

    /// The open incidents as this process knows them: those loaded at start
    /// and every occurrence since, until a release covers them.
    pub fn open_incidents(&self) -> Vec<Incident> {
        self.lock().incidents.values().map(|open| open.incident.clone()).collect()
    }

    /// The cutover completion's gate check (ADR-0056 step 8m-5b; 8m PLAN-r4
    /// §6.4 step 5), in one critical section of the gate mutex, so no
    /// occurrence lands between its parts: the generation still `generation`
    /// (the one completion's fresh read compared), the latch clear, no open
    /// incident and no pending evidence. Synchronous: its caller holds its
    /// database rows and awaits nothing while it runs.
    pub fn certificate_unmoved(&self, generation: i64) -> Result<(), CertificateGateRefusal> {
        let state = self.lock();
        if state.generation() != generation {
            return Err(CertificateGateRefusal::Moved);
        }
        if self.latch.load(Ordering::SeqCst) {
            return Err(CertificateGateRefusal::Latched);
        }
        if !state.incidents.is_empty() {
            return Err(CertificateGateRefusal::Incident);
        }
        if state.pending_evidence().blocks_publication() {
            return Err(CertificateGateRefusal::Pending);
        }
        Ok(())
    }

    /// The epoch this start recorded, if it recorded one.
    pub fn epoch(&self) -> Option<EpochView> {
        self.lock().epoch
    }

    /// Refuse every venue mutation from now on, permit or not (PS-1): only
    /// before the epoch begins, so no mutation of this process can precede
    /// it. Nothing clears it.
    pub fn refuse_mutations(&self, reason: ReadOnlyReason) -> Result<(), EpochAlreadyBegun> {
        let mut state = self.lock();
        if state.epoch.is_some() {
            return Err(EpochAlreadyBegun);
        }
        state.read_only = Some(reason);
        Ok(())
    }

    /// Replace the reason of a refusal already set (8m-6's mode labels);
    /// whether one was set. It never sets or clears a refusal.
    pub fn label_read_only(&self, reason: ReadOnlyReason) -> bool {
        self.lock().read_only.as_mut().map(|current| *current = reason).is_some()
    }

    /// The read-only refusal, when this process has one.
    pub fn read_only(&self) -> Option<ReadOnlyReason> {
        self.lock().read_only
    }

    /// Record an occurrence of `reason` (design §2.7), for a caller holding no
    /// lock of this gate or the journal.
    pub fn record(&self, reason: IncidentReason) -> Occurrence {
        let occurrence = self.lock().occur(reason);
        occurrence.log();
        occurrence
    }

    /// Seed the generation and the incidents from this process's epoch,
    /// before any venue request (design §3). `unclean` is the generation the
    /// epoch's own transaction recorded an unclean start at, `epoch_seq << 32
    /// | 1`; `open` is every incident on record no release covered, that one
    /// included. Any open incident closes the fence.
    pub fn begin_epoch(&self, view: EpochView, unclean: Option<i64>, open: Vec<Incident>) {
        let mut state = self.lock();
        state.epoch_seq = view.epoch_seq;
        state.epoch = Some(view);
        if unclean.is_some() {
            state.counter = state.counter.max(1);
        }
        for incident in open {
            match state.incidents.get_mut(&incident.reason) {
                // Only an occurrence before the epoch was known: merge, and
                // write the merged row.
                Some(here) => {
                    let mine = &mut here.incident;
                    mine.first_at = mine.first_at.min(incident.first_at);
                    mine.last_at = mine.last_at.max(incident.last_at);
                    mine.first_generation = mine.first_generation.min(incident.first_generation);
                    mine.last_generation = mine.last_generation.max(incident.last_generation);
                    mine.count += incident.count;
                    here.version += 1;
                },
                None => {
                    state.incidents.insert(incident.reason, OpenIncident {
                        incident,
                        origin: None,
                        version: 1,
                        landed: 1,
                    });
                },
            }
        }
        if !state.incidents.is_empty() {
            state.fenced = true;
        }
    }

    /// After a release covering generations up to `released`: drop the
    /// incidents it released, and open the fence only if the generation is
    /// still `released` and the latch clear. Whether the fence is open.
    pub(crate) fn release_through(&self, released: i64) -> bool {
        let mut state = self.lock();
        state.incidents.retain(|_, open| open.incident.last_generation > released);
        if state.generation() == released
            && state.incidents.is_empty()
            && !self.latch.load(Ordering::SeqCst)
        {
            state.fenced = false;
        }
        !state.fenced
    }

    /// Tell the observer of an entry refused for its key; with no gate lock.
    pub(crate) fn observe_entry_refused_ownership(&self) {
        if let Some(observer) = self.observer.get() {
            observer.entry_refused_ownership();
        }
    }

    /// Whether the orphan sweep's cancels are withheld now (design §2.9).
    pub fn orphan_cancel_vetoed(&self) -> bool {
        self.lock().vetoes_orphan_cancel()
    }

    /// Refuse the ordinary class from now on.
    /// Test seam (8l-7b): move the invalidity generation alone, with no
    /// fence, latch or pending evidence.
    #[cfg(all(test, feature = "crash-points"))]
    pub(crate) fn invalidate_for_test(&self) {
        self.lock().invalidate();
    }

    pub fn begin_draining(&self) {
        let mut state = self.lock();
        state.phase = state.phase.max(Phase::Draining);
    }

    /// Refuse every new operation from now on.
    pub fn begin_closing(&self) {
        self.lock().phase = Phase::Closing;
    }

    /// Wait until no permit is held, or `deadline`. Whether none is.
    pub async fn wait_no_permits(&self, deadline: Instant) -> bool {
        loop {
            let drained = self.drained.notified();
            tokio::pin!(drained);
            drained.as_mut().enable();
            if self.lock().permits == 0 {
                return true;
            }
            if tokio::time::timeout_at(deadline, drained).await.is_err() {
                return self.lock().permits == 0;
            }
        }
    }

    /// Take a slot of `class`. Nothing else changes when it is refused.
    pub(crate) fn acquire(&self, class: SlotClass) -> Result<(), PermitRefusal> {
        let mut state = self.lock();
        if state.phase >= class.refused_from() {
            return Err(PermitRefusal::Stopping(state.phase));
        }
        match class {
            SlotClass::Ordinary if state.ordinary >= ORDINARY_API_SLOTS => {
                state.busy_ordinary += 1;
                return Err(PermitRefusal::Busy(class));
            },
            SlotClass::Ordinary => state.ordinary += 1,
            SlotClass::Protective if state.protective >= PROTECTIVE_API_SLOTS => {
                state.busy_protective += 1;
                return Err(PermitRefusal::Busy(class));
            },
            SlotClass::Protective => state.protective += 1,
            SlotClass::Internal(slot) => {
                if state.internal[slot.index()] {
                    return Err(PermitRefusal::Busy(class));
                }
                state.internal[slot.index()] = true;
            },
        }
        state.permits += 1;
        Ok(())
    }

    pub(crate) fn release(&self, class: SlotClass) {
        let mut state = self.lock();
        match class {
            SlotClass::Ordinary => state.ordinary = state.ordinary.saturating_sub(1),
            SlotClass::Protective => state.protective = state.protective.saturating_sub(1),
            SlotClass::Internal(slot) => state.internal[slot.index()] = false,
        }
        state.permits = state.permits.saturating_sub(1);
        let none_left = state.permits == 0;
        drop(state);
        if none_left {
            self.drained.notify_waiters();
        }
    }

    /// A permit dropped without completion: whatever it was doing may have
    /// reached the venue with nothing left to record the answer.
    pub(crate) fn abort(&self, kind: OperationKind) {
        // Its slot is still held: the permit releases it only after this
        // returns, so a stop that sees no permit already sees the latch. Set
        // under the mutex with the count all the same.
        let mut state = self.lock();
        state.aborted += 1;
        let occurrence = state.occur(IncidentReason::OperationAborted);
        drop(state);
        error!(kind = kind.as_str(), "Operation dropped before completing; latch set");
        occurrence.log();
        if let Some(observer) = self.observer.get() {
            observer.operation_aborted(kind);
        }
    }

    /// The choke point, called by every signed venue mutation before it is
    /// sent. `what` names the request, for the log.
    ///
    /// # Errors
    /// Without a permit of this gate, once the daemon is stopping.
    pub fn mutation(&self, what: &str) -> Result<(), MutationRefused> {
        // A read-only process refuses first, before the veto and the permit:
        // nothing sent, no latch, no incident; a sweep's cancel is withheld.
        // The observer is told with no gate lock held.
        let read_only = self.lock().read_only;
        if let Some(reason) = read_only {
            ORPHAN_SWEEP_CANCEL.try_with(|c| c.withheld.store(true, Ordering::SeqCst)).ok();
            warn!(what, reason = reason.as_str(), "Venue mutation refused: read-only process");
            if let Some(observer) = self.observer.get() {
                observer.mutation_refused(reason);
            }
            return Err(MutationRefused::ReadOnly(reason));
        }
        // The orphan-cancel veto's binding check (design §2.9), under the mutex
        // every occurrence takes: one that closes the fence after this lets
        // this cancel go as in flight, one before it refuses it.
        if let Ok(context) = ORPHAN_SWEEP_CANCEL.try_with(Arc::clone) {
            let mut state = self.lock();
            if state.vetoes_orphan_cancel() {
                state.orphan_cancels_withheld += 1;
                context.withheld.store(true, Ordering::SeqCst);
                drop(state);
                warn!(what, "Orphan-sweep cancel withheld at its handoff; nothing sent");
                return Err(MutationRefused::OrphanCancelWithheld);
            }
            state.orphan_cancels_passed += 1;
            context.passed.store(true, Ordering::SeqCst);
        }
        if order_journal::holds_permit_of(self) {
            return Ok(());
        }
        let mut state = self.lock();
        if state.phase != Phase::Open {
            return Err(MutationRefused::Stopping(state.phase));
        }
        // Counted and latched before the mutex that let it through is
        // released: a stop that moves the phase after this sees the latch,
        // however long this thread then pauses before its request.
        state.unpermitted += 1;
        let occurrence = state.occur(IncidentReason::UnpermittedMutation);
        drop(state);
        #[cfg(test)]
        tests::after_an_unpermitted_pass(self);
        warn!(what, "Venue mutation without an operation permit; latch set");
        occurrence.log();
        if let Some(observer) = self.observer.get() {
            observer.unpermitted_mutation();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    thread_local! {
        /// Run where an unpermitted mutation has been let through and its
        /// thread could pause before its request.
        static AFTER_AN_UNPERMITTED_PASS: Cell<Option<fn(&OperationGate)>> = const { Cell::new(None) };
    }

    pub(super) fn after_an_unpermitted_pass(gate: &OperationGate) {
        if let Some(hook) = AFTER_AN_UNPERMITTED_PASS.with(Cell::take) {
            hook(gate);
        }
    }

    fn gate() -> OperationGate {
        OperationGate::new(Arc::new(AtomicBool::new(false)))
    }

    #[test]
    fn every_class_has_its_own_slots() {
        let gate = gate();
        for _ in 0..ORDINARY_API_SLOTS {
            gate.acquire(SlotClass::Ordinary).unwrap();
        }
        assert_eq!(
            gate.acquire(SlotClass::Ordinary),
            Err(PermitRefusal::Busy(SlotClass::Ordinary))
        );
        // A full ordinary class takes nothing from the others.
        for _ in 0..PROTECTIVE_API_SLOTS {
            gate.acquire(SlotClass::Protective).unwrap();
        }
        assert_eq!(
            gate.acquire(SlotClass::Protective),
            Err(PermitRefusal::Busy(SlotClass::Protective))
        );
        for slot in [
            InternalSlot::MainLoop,
            InternalSlot::ReconciliationScan,
            InternalSlot::FundingPoll,
            InternalSlot::Startup,
        ] {
            gate.acquire(SlotClass::Internal(slot)).unwrap();
            assert_eq!(
                gate.acquire(SlotClass::Internal(slot)),
                Err(PermitRefusal::Busy(SlotClass::Internal(slot)))
            );
        }
        let snapshot = gate.snapshot();
        assert_eq!(snapshot.permits, ALLOCATED_SLOTS);
        assert_eq!((snapshot.busy_ordinary, snapshot.busy_protective), (1, 1));

        gate.release(SlotClass::Ordinary);
        gate.acquire(SlotClass::Ordinary).unwrap();
    }

    #[test]
    fn the_phases_refuse_ordinary_first_and_everything_last() {
        let gate = gate();
        gate.begin_draining();
        assert_eq!(
            gate.acquire(SlotClass::Ordinary),
            Err(PermitRefusal::Stopping(Phase::Draining))
        );
        gate.acquire(SlotClass::Protective).unwrap();
        gate.acquire(SlotClass::Internal(InternalSlot::MainLoop)).unwrap();

        gate.begin_closing();
        gate.begin_draining();
        assert_eq!(gate.phase(), Phase::Closing, "a phase never moves back");
        for class in [
            SlotClass::Ordinary,
            SlotClass::Protective,
            SlotClass::Internal(InternalSlot::ReconciliationScan),
        ] {
            assert_eq!(gate.acquire(class), Err(PermitRefusal::Stopping(Phase::Closing)));
        }
        // Refusals while stopping are not counted as busy.
        assert_eq!(gate.snapshot().busy_ordinary, 0);
    }

    #[test]
    fn the_scope_table_maps_each_operation_to_its_class() {
        use OperationKind::*;
        for kind in [Arm, Signal, Approve, FundingExecute, RecoverSpotUsdt] {
            assert_eq!(kind.class(), SlotClass::Ordinary, "{kind:?}");
        }
        for kind in [CancelOrClose, Panic, MonthlyHalt, ReconcileClose] {
            assert_eq!(kind.class(), SlotClass::Protective, "{kind:?}");
        }
        assert_eq!(MainLoop.class(), SlotClass::Internal(InternalSlot::MainLoop));
        assert_eq!(SignalListener.class(), SlotClass::Internal(InternalSlot::MainLoop));
        assert_eq!(
            ReconciliationScan.class(),
            SlotClass::Internal(InternalSlot::ReconciliationScan)
        );
        assert_eq!(FundingPoll.class(), SlotClass::Internal(InternalSlot::FundingPoll));
        assert_eq!(Startup.class(), SlotClass::Internal(InternalSlot::Startup));
    }

    #[test]
    fn an_unpermitted_mutation_is_counted_while_open_and_refused_after() {
        let latch = Arc::new(AtomicBool::new(false));
        let gate = OperationGate::new(Arc::clone(&latch));
        assert_eq!(gate.mutation("POST /order"), Ok(()));
        assert_eq!(gate.snapshot().unpermitted, 1);
        assert!(latch.load(Ordering::SeqCst));

        gate.begin_draining();
        assert_eq!(gate.mutation("POST /order"), Err(MutationRefused::Stopping(Phase::Draining)));
        gate.begin_closing();
        assert_eq!(gate.mutation("DELETE /order"), Err(MutationRefused::Stopping(Phase::Closing)));
        assert_eq!(gate.snapshot().unpermitted, 1, "a refused one is not sent or counted");
    }

    /// A stop that moves the phase while an unpermitted mutation, already let
    /// through, has yet to reach its request finds the latch set and the
    /// mutation counted: it can never mark the stop clean past it.
    #[test]
    fn a_stop_after_an_unpermitted_mutation_passed_sees_its_latch() {
        thread_local! {
            static SEEN: Cell<Option<(bool, u64)>> = const { Cell::new(None) };
        }
        AFTER_AN_UNPERMITTED_PASS.with(|hook| {
            hook.set(Some(|gate| {
                gate.begin_draining();
                gate.begin_closing();
                let seen = (gate.latch.load(Ordering::SeqCst), gate.snapshot().unpermitted);
                SEEN.with(|cell| cell.set(Some(seen)));
            }))
        });
        let gate = gate();
        assert_eq!(gate.mutation("POST /order"), Ok(()));
        assert_eq!(SEEN.with(Cell::get), Some((true, 1)), "the stop saw the latch and the count");
        assert_eq!(gate.snapshot().unpermitted, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_for_no_permit_ends_at_the_last_release_or_the_deadline() {
        let gate = Arc::new(gate());
        assert!(gate.wait_no_permits(Instant::now()).await);

        gate.acquire(SlotClass::Protective).unwrap();
        let started = Instant::now();
        let released = {
            let gate = Arc::clone(&gate);
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                gate.release(SlotClass::Protective);
            })
        };
        assert!(gate.wait_no_permits(started + std::time::Duration::from_secs(10)).await);
        assert_eq!(started.elapsed(), std::time::Duration::from_secs(3));
        released.await.unwrap();

        gate.acquire(SlotClass::Protective).unwrap();
        let started = Instant::now();
        assert!(!gate.wait_no_permits(started + std::time::Duration::from_secs(10)).await);
        assert_eq!(started.elapsed(), std::time::Duration::from_secs(10));
    }

    /// Every occurrence moves the invalidity generation once, under the
    /// mutex; the release that opens the fence again moves nothing.
    #[test]
    fn occurrence_moves_the_invalidity_generation() {
        let gate = gate();
        let mut expected = 0;
        assert_eq!(gate.invalidity_marks().generation, expected);
        for reason in IncidentReason::ALL {
            gate.record(reason);
            expected += 1;
            assert_eq!(gate.invalidity_marks().generation, expected, "{reason:?}");
        }
        assert_eq!(gate.mutation("POST /order"), Ok(()), "unpermitted: an occurrence");
        gate.abort(OperationKind::Arm);
        assert_eq!(gate.invalidity_marks().generation, expected + 2);

        let fresh = self::gate();
        fresh.record(IncidentReason::UncertainOutcome);
        assert!(fresh.release_through(fresh.generation()), "a non-latching release opens");
        assert_eq!(fresh.invalidity_marks().generation, 1, "a release never moves it");
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(24))]

        /// Concurrent invalidators of every reason and a reader: each read is
        /// ordered wholly before or after each move, so reads never go back
        /// and the final value counts every move.
        #[test]
        fn invalidity_generation_counts_every_concurrent_move(
            plan in proptest::collection::vec((0..IncidentReason::ALL.len(), 1_u64..120), 1..6)
        ) {
            let gate = gate();
            let total: u64 = plan.iter().map(|(_, moves)| moves).sum();
            std::thread::scope(|scope| {
                for &(reason, moves) in &plan {
                    let gate = &gate;
                    scope.spawn(move || {
                        for _ in 0..moves {
                            gate.record(IncidentReason::ALL[reason]);
                        }
                    });
                }
                scope.spawn(|| {
                    let mut last = 0;
                    while last < total {
                        let read = gate.invalidity_marks().generation;
                        assert!(read >= last, "{read} after {last}");
                        last = read;
                    }
                });
            });
            proptest::prop_assert_eq!(gate.invalidity_marks().generation, total);
        }
    }

    /// No receiver can be bound in a production build, so no evidence can be
    /// registered: unbound reads as none pending for publication, and stays
    /// distinguishable for the entry path (8l-7).
    #[test]
    fn unbound_slot_reads_no_pending() {
        let gate = gate();
        assert_eq!(gate.pending_evidence(), PendingEvidence::Unbound);
        assert!(!gate.pending_evidence().blocks_publication());
        assert!(PendingEvidence::Pending.blocks_publication());
        assert!(!PendingEvidence::Clear.blocks_publication());
        gate.record(IncidentReason::StreamSuspended);
        assert_eq!(gate.invalidity_marks(), InvalidityMarks {
            generation: 1,
            pending: PendingEvidence::Unbound
        });
    }

    /// The cutover completion's check (8m-5b): clean at the captured
    /// generation; a moved generation, an open incident (nonlatching, so the
    /// latch alone does not explain it) and a set latch each refuse.
    #[test]
    fn the_certificate_check_refuses_any_moved_part() {
        let latch = Arc::new(AtomicBool::new(false));
        let gate = OperationGate::new(Arc::clone(&latch));
        let captured = gate.generation();
        assert_eq!(gate.certificate_unmoved(captured), Ok(()));
        assert_eq!(gate.certificate_unmoved(captured + 1), Err(CertificateGateRefusal::Moved));
        gate.record(IncidentReason::UncertainOutcome);
        assert_eq!(gate.certificate_unmoved(captured), Err(CertificateGateRefusal::Moved));
        assert_eq!(
            gate.certificate_unmoved(gate.generation()),
            Err(CertificateGateRefusal::Incident)
        );
        let clean = OperationGate::new(Arc::clone(&latch));
        latch.store(true, Ordering::SeqCst);
        assert_eq!(
            clean.certificate_unmoved(clean.generation()),
            Err(CertificateGateRefusal::Latched)
        );
        assert_eq!(clean.pending_evidence(), PendingEvidence::Unbound);
    }

    /// PS-1's refusal: counts what a read-only gate reports.
    #[derive(Default)]
    struct Refusals(std::sync::Mutex<Vec<ReadOnlyReason>>);

    impl GateObserver for Refusals {
        fn unpermitted_mutation(&self) {}
        fn operation_aborted(&self, _: OperationKind) {}
        fn mutation_refused(&self, reason: ReadOnlyReason) {
            self.0.lock().unwrap().push(reason);
        }
    }

    const EPOCH: EpochView = EpochView { epoch_seq: 7, unclean_reason: None };

    /// PS-1: the refusal is set only before the epoch, and after it only its
    /// reason can change; nothing clears it. An unrefused gate keeps today's
    /// behaviour, and once its epoch began it can no longer be refused.
    #[test]
    fn the_refusal_is_fixed_before_the_epoch() {
        let gate = gate();
        assert!(!gate.label_read_only(ReadOnlyReason::Cutover), "nothing to label");
        assert_eq!(gate.read_only(), None);
        assert_eq!(gate.refuse_mutations(ReadOnlyReason::NonTrading), Ok(()));
        gate.begin_epoch(EPOCH, None, Vec::new());
        assert_eq!(gate.refuse_mutations(ReadOnlyReason::PreActivation), Err(EpochAlreadyBegun));
        assert_eq!(gate.read_only(), Some(ReadOnlyReason::NonTrading));
        for reason in [ReadOnlyReason::Cutover, ReadOnlyReason::UidMismatch] {
            assert!(gate.label_read_only(reason));
            assert_eq!(gate.read_only(), Some(reason));
            assert_eq!(gate.mutation("POST /api/v3/order"), Err(MutationRefused::ReadOnly(reason)));
        }
        assert_eq!(
            MutationRefused::ReadOnly(ReadOnlyReason::NonTrading).to_string(),
            "venue mutation refused: read-only process (non_trading)"
        );
        let reasons = [
            ReadOnlyReason::NonTrading,
            ReadOnlyReason::Cutover,
            ReadOnlyReason::PreActivation,
            ReadOnlyReason::UidMismatch,
        ];
        assert_eq!(reasons.map(ReadOnlyReason::as_str), [
            "non_trading",
            "cutover",
            "pre_activation",
            "uid_mismatch"
        ]);

        let late = self::gate();
        late.begin_epoch(EPOCH, None, Vec::new());
        assert_eq!(late.refuse_mutations(ReadOnlyReason::NonTrading), Err(EpochAlreadyBegun));
        assert!(!late.label_read_only(ReadOnlyReason::NonTrading));
        assert_eq!(late.read_only(), None);
        assert_eq!(late.mutation("POST /order"), Ok(()), "today's unpermitted pass");
        assert_eq!(late.snapshot().unpermitted, 1);
    }

    /// PS-1: the refusal comes before the permit pass. Permits are still
    /// given (reads and F's release need them), and a holder's mutation is
    /// refused all the same; an ordinary gate lets the same holder through.
    #[tokio::test]
    async fn a_permit_holder_cannot_mutate_on_a_non_trading_gate() {
        for read_only in [true, false] {
            let journal = Arc::new(crate::order_journal::OrderJournal::unpersisted());
            if read_only {
                journal.gate().refuse_mutations(ReadOnlyReason::NonTrading).unwrap();
            }
            let permit = journal.acquire(OperationKind::Panic).unwrap();
            let sent =
                permit.scope(async { journal.gate().mutation("DELETE /api/v3/order") }).await;
            permit.complete();
            let expected = if read_only {
                Err(MutationRefused::ReadOnly(ReadOnlyReason::NonTrading))
            } else {
                Ok(())
            };
            assert_eq!(sent, expected, "read-only {read_only}");
            assert_eq!(journal.gate().snapshot().unpermitted, 0);
        }
    }

    /// PS-1: a refused mutation sends nothing to fence: no incident, latch,
    /// count, fence or generation move; an orphan sweep's cancel is withheld,
    /// never passed; the observer counts each refusal by reason.
    #[tokio::test]
    async fn a_refused_mutation_opens_no_incident() {
        let journal = Arc::new(crate::order_journal::OrderJournal::unpersisted());
        let gate = journal.gate();
        let refusals = Arc::new(Refusals::default());
        gate.set_observer(Arc::clone(&refusals) as Arc<dyn GateObserver>);
        gate.refuse_mutations(ReadOnlyReason::NonTrading).unwrap();
        gate.begin_epoch(EPOCH, None, Vec::new());
        let before = (gate.snapshot(), gate.invalidity_marks());
        let refused = Err(MutationRefused::ReadOnly(ReadOnlyReason::NonTrading));
        assert_eq!(gate.mutation("POST /api/v3/order"), refused);
        let sweep = Arc::new(OrphanSweepCancel::default());
        let swept = orphan_sweep_cancel(Arc::clone(&sweep), async {
            gate.mutation("DELETE /api/v3/order")
        });
        assert_eq!(swept.await, refused);
        assert!(sweep.withheld() && !sweep.passed());
        assert_eq!((gate.snapshot(), gate.invalidity_marks()), before);
        assert!(gate.open_incidents().is_empty() && !gate.fenced() && !journal.latch_set());
        assert_eq!(*refusals.0.lock().unwrap(), [ReadOnlyReason::NonTrading; 2]);
    }

    #[derive(Debug, Clone, Copy)]
    enum Step {
        Refuse(ReadOnlyReason),
        Label(ReadOnlyReason),
        BeginEpoch,
        Mutation,
    }

    fn step() -> impl proptest::strategy::Strategy<Value = Step> {
        use proptest::prelude::*;
        let reason = proptest::sample::select(vec![
            ReadOnlyReason::NonTrading,
            ReadOnlyReason::Cutover,
            ReadOnlyReason::PreActivation,
            ReadOnlyReason::UidMismatch,
        ]);
        prop_oneof![
            reason.clone().prop_map(Step::Refuse),
            reason.prop_map(Step::Label),
            Just(Step::BeginEpoch),
            Just(Step::Mutation),
            Just(Step::Mutation),
        ]
    }

    /// One step as a thread ran it: tickets of a shared counter taken just
    /// before and just after, so "a ended before b began" is `a.1 < b.0`.
    type Ran = (u64, u64, Step, bool);

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(64))]

        /// PS-1: from several threads, random refusals, labels, epochs and
        /// mutations. Every mutation begun after a refusal succeeded is
        /// refused, every refusal begun after an epoch began fails, a label
        /// never creates a refusal, and the refusal is never cleared.
        #[test]
        fn property_no_mutation_passes_a_non_trading_gate(
            plan in proptest::collection::vec(proptest::collection::vec(step(), 1..8), 2..5)
        ) {
            use std::sync::atomic::AtomicU64;
            let gate = gate();
            let tickets = AtomicU64::new(0);
            let ran: Vec<Ran> = std::thread::scope(|scope| {
                let threads: Vec<_> = plan
                    .iter()
                    .map(|steps| {
                        let (gate, tickets) = (&gate, &tickets);
                        scope.spawn(move || {
                            steps.iter().map(|&step| {
                                let begun = tickets.fetch_add(1, Ordering::SeqCst);
                                let ok = match step {
                                    Step::Refuse(reason) => gate.refuse_mutations(reason).is_ok(),
                                    Step::Label(reason) => gate.label_read_only(reason),
                                    Step::BeginEpoch => {
                                        gate.begin_epoch(EPOCH, None, Vec::new());
                                        true
                                    },
                                    Step::Mutation => gate.mutation("POST /api/v3/order").is_ok(),
                                };
                                (begun, tickets.fetch_add(1, Ordering::SeqCst), step, ok)
                            })
                            .collect::<Vec<Ran>>()
                        })
                    })
                    .collect();
                threads.into_iter().flat_map(|thread| thread.join().unwrap()).collect()
            });
            let refused = ran.iter().filter(|r| matches!(r.2, Step::Refuse(_)) && r.3).map(|r| r.1).min();
            let epoch = ran.iter().filter(|r| matches!(r.2, Step::BeginEpoch)).map(|r| r.1).min();
            for &(begun, _, step, ok) in &ran {
                match step {
                    Step::Mutation if refused.is_some_and(|at| at < begun) => {
                        proptest::prop_assert!(!ok, "a mutation passed after the refusal");
                    },
                    Step::Refuse(_) if epoch.is_some_and(|at| at < begun) => {
                        proptest::prop_assert!(!ok, "a refusal landed after the epoch");
                    },
                    _ => {},
                }
            }
            proptest::prop_assert_eq!(gate.read_only().is_some(), refused.is_some());
        }
    }
}
