//! ADR-0056 step 8l-7b without a database: a balance entry's linearized
//! authorization against the stub's modelled accounting row (8l-7 DESIGN-r4
//! §2, §4). The pending-evidence owner binds only under the `crash-points`
//! test feature, so the cases that authorize live there; an unbound journal
//! refuses every entry in every build.
use chrono::Datelike as _;
use rust_decimal_macros::dec;

use super::*;
use crate::venue::SubmitAttemptLedger;

const BOUND: Duration = Duration::from_millis(100);

fn this_month() -> NaiveDate {
    Utc::now().date_naive().with_day(1).unwrap()
}

fn admission(month: NaiveDate) -> AdmissionRow {
    AdmissionRow {
        position_id: Uuid::now_v7(),
        symbol: "BTCUSDT".to_string(),
        decided_month: month,
        taker_bps: dec!(10),
        gap_bps: dec!(10),
        notional_margin_bps: dec!(200),
        min_notional: dec!(5),
        lot_step: dec!(0.00001),
        fee_asset_policy: "base".to_string(),
        envelope_source: "test metadata".to_string(),
        envelope_as_of: Utc::now(),
        envelope_hash: "test-envelope".to_string(),
        planned_qty: dec!(0.0001),
        requested_qty: dec!(0.00011),
        reference_price: dec!(73284.01),
        remainder_reserve: dec!(0.00008),
        admission_charge: dec!(6.7521),
        initial_trigger: dec!(65955.60),
    }
}

struct Rig {
    backend: Arc<StubJournalBackend>,
    journal: Arc<OrderJournal>,
    ledger: SubmitAttemptLedger,
    #[cfg(feature = "crash-points")]
    _owner: Option<crate::gate::PendingExecutionOwner>,
}

impl Rig {
    fn new(bound: bool) -> Self {
        let backend = Arc::new(StubJournalBackend::default());
        backend.model_accounting(10);
        let journal = Arc::new(
            OrderJournal::new(backend.clone(), &VenueId::new(VenueId::BINANCE_SPOT))
                .with_commit_bound(BOUND)
                .with_one_attempt_per_client_id(true)
                .with_balance_account(true),
        );
        journal.gate().begin_epoch(
            crate::gate::EpochView { epoch_seq: 7, unclean_reason: None },
            None,
            Vec::new(),
        );
        #[cfg(feature = "crash-points")]
        let owner =
            bound.then(|| journal.gate().bind_pending_execution(Uuid::from_u128(0xe9)).unwrap());
        #[cfg(not(feature = "crash-points"))]
        let _ = bound;
        let ledger = SubmitAttemptLedger::one_attempt(64);
        ledger.attach_journal(journal.clone());
        Self {
            backend,
            journal,
            ledger,
            #[cfg(feature = "crash-points")]
            _owner: owner,
        }
    }

    /// An entry decided now, at the row's version and the gate's generation.
    fn open(&self, id: &str, month: NaiveDate) -> JournaledIntent {
        let terms = admission(month);
        let decision = EntryDecision {
            version: self.backend.accounting_version().unwrap(),
            generation: self.journal.gate().invalidity_marks().generation,
        };
        let spec = IntentSpec {
            position_id: Some(terms.position_id),
            kind: IntentKind::Entry,
            client_order_id: id.to_string(),
            cancels_order_id: None,
            params: Value::Null,
        };
        self.journal.open_balance_entry(spec, terms, decision).unwrap()
    }

    #[cfg(feature = "crash-points")]
    fn authorization(&self, id: &str) -> Authorization {
        self.journal
            .lock()
            .intents
            .get(id)
            .map_or(Authorization::None, |m| m.authorization)
    }

    fn listed(&self, intent: &JournaledIntent) -> bool {
        self.journal.proven_unsent().contains(&intent.intent_id())
    }

    fn outcome(&self, id: &str) -> Option<OutcomeRow> {
        self.backend.row(id).and_then(|row| row.outcome)
    }

    /// The transport's send start, the request never polled.
    fn transport(&self, id: &str) -> Result<(), SendRefusal> {
        self.ledger.begin_send(id).map(drop)
    }
}

fn refused_with(result: Result<SendAuthorization, SendRefusal>, needle: &str) {
    match result {
        Err(SendRefusal::NotSent(why)) => assert!(why.contains(needle), "{why}"),
        Err(other) => panic!("expected a NotSent with {needle:?}, got {other:?}"),
        Ok(_) => panic!("expected a refusal with {needle:?}, got an authorization"),
    }
}

/// Unbound (no pending-evidence owner): every spot entry is refused, in
/// every build, after its strict commit, and is proven unsent.
#[tokio::test]
async fn an_unbound_owner_refuses_every_entry() {
    let rig = Rig::new(false);
    let op = rig.journal.begin_operation();
    op.scope(async {
        let entry = rig.open("unbound", this_month());
        refused_with(rig.journal.authorize_entry_send(&entry).await, "no pending-evidence owner");
        assert!(rig.listed(&entry));
        assert!(rig.transport("unbound").is_err());
        rig.journal.finish_failed(&entry).await;
        assert!(rig.outcome("unbound").unwrap().not_sent);
        assert!(!rig.listed(&entry), "retired once not_sent is durable");
    })
    .await;
}

/// `authorize_send` refuses a balance entry; the transport refuses one with
/// no authorization.
#[tokio::test]
async fn the_linearized_path_cannot_be_bypassed() {
    let rig = Rig::new(false);
    let op = rig.journal.begin_operation();
    op.scope(async {
        let entry = rig.open("bypass", this_month());
        refused_with(
            rig.journal.authorize_send(&entry, WriteClass::Strict).await,
            "authorized by authorize_entry_send",
        );
        assert!(rig.backend.row("bypass").is_none(), "nothing committed");
        assert!(rig.transport("bypass").is_err());
    })
    .await;
}

#[cfg(feature = "crash-points")]
mod bound {
    use super::*;

    /// Authorized once, inside the row lock, and taken once by the transport.
    #[tokio::test]
    async fn an_entry_is_authorized_and_taken_once() {
        let rig = Rig::new(true);
        let op = rig.journal.begin_operation();
        op.scope(async {
            let entry = rig.open("happy", this_month());
            let guard = rig.journal.authorize_entry_send(&entry).await.unwrap();
            assert_eq!(rig.backend.accounting_version(), Some(11), "strict commit bumped v");
            assert_eq!(rig.authorization("happy"), Authorization::Ready);
            assert_eq!(rig.journal.lock().intents["happy"].tickets, 1);
            rig.transport("happy").unwrap();
            assert_eq!(rig.authorization("happy"), Authorization::Taken);
            assert!(rig.transport("happy").is_err(), "taken once");
            assert_eq!(rig.journal.lock().intents["happy"].tickets, 1, "no second ticket");
            drop(guard);
            assert!(!rig.listed(&entry), "a taken authorization is possibly sent");
            rig.journal.finish_failed(&entry).await;
            assert!(rig.outcome("happy").unwrap().is_uncertain(), "the ticket rule");
        })
        .await;
    }

    /// A writer bumps the row between the strict commit and the row lock.
    #[tokio::test]
    async fn version_change_between_budget_and_authorization_refuses() {
        let rig = Rig::new(true);
        let op = rig.journal.begin_operation();
        op.scope(async {
            let entry = rig.open("moved", this_month());
            let hold = Arc::new(tokio::sync::Notify::new());
            rig.backend.push_authorize_fault(AuthorizeFault::HoldBeforeRow(hold.clone()));
            let writer = async {
                tokio::task::yield_now().await;
                rig.backend.bump_accounting();
                hold.notify_one();
            };
            let (result, ()) = tokio::join!(rig.journal.authorize_entry_send(&entry), writer);
            refused_with(result, "not 11");
            assert!(!rig.journal.lock().intents["moved"].ticket_issued, "no ticket");
            assert!(rig.listed(&entry));
        })
        .await;
    }

    /// Only the generation differs: no fence, latch or pending evidence.
    #[tokio::test]
    async fn memory_invalidation_before_authorization_refuses() {
        let rig = Rig::new(true);
        let op = rig.journal.begin_operation();
        op.scope(async {
            let entry = rig.open("generation", this_month());
            rig.journal.gate().invalidate_for_test();
            assert!(!rig.journal.gate().snapshot().fenced);
            refused_with(rig.journal.authorize_entry_send(&entry).await, "generation moved");
            assert!(!rig.journal.lock().intents["generation"].ticket_issued);
            assert!(rig.listed(&entry));
        })
        .await;
    }

    #[tokio::test]
    async fn pending_evidence_refuses() {
        let rig = Rig::new(true);
        let op = rig.journal.begin_operation();
        op.scope(async {
            let entry = rig.open("pending", this_month());
            rig.journal.gate().hold_pending_for_test(true);
            refused_with(rig.journal.authorize_entry_send(&entry).await, "evidence is pending");
            assert!(rig.listed(&entry));
        })
        .await;
    }

    #[tokio::test]
    async fn the_journal_latch_alone_refuses() {
        let rig = Rig::new(true);
        let op = rig.journal.begin_operation();
        op.scope(async {
            let entry = rig.open("latched", this_month());
            rig.journal.latch.store(true, Ordering::SeqCst);
            refused_with(rig.journal.authorize_entry_send(&entry).await, "latch is set");
        })
        .await;
    }

    /// A non-latching occurrence fences; the decision is taken after it, so
    /// only the fence differs.
    #[tokio::test]
    async fn the_fence_alone_refuses() {
        let rig = Rig::new(true);
        rig.journal.gate().record(IncidentReason::VenueDiscrepancy);
        assert!(!rig.journal.latch_set());
        let op = rig.journal.begin_operation();
        op.scope(async {
            let entry = rig.open("fenced", this_month());
            refused_with(rig.journal.authorize_entry_send(&entry).await, "fenced");
        })
        .await;
    }

    #[tokio::test]
    async fn a_draining_phase_alone_refuses() {
        let rig = Rig::new(true);
        let op = rig.journal.begin_operation();
        op.scope(async {
            let entry = rig.open("draining", this_month());
            rig.journal.gate().begin_draining();
            assert!(!rig.journal.gate().snapshot().fenced);
            refused_with(rig.journal.authorize_entry_send(&entry).await, "draining");
        })
        .await;
    }

    #[tokio::test]
    async fn budget_decided_before_b_authorized_after_b_is_not_sent() {
        let rig = Rig::new(true);
        let op = rig.journal.begin_operation();
        op.scope(async {
            let last_month = this_month().pred_opt().unwrap().with_day(1).unwrap();
            let entry = rig.open("boundary", last_month);
            refused_with(rig.journal.authorize_entry_send(&entry).await, "month changed");
            assert!(rig.listed(&entry));
        })
        .await;
    }

    /// The ticket is issued inside the row lock: at the callback boundary the
    /// row is held and the ticket, its count, the gate's send counter and the
    /// operation's ticket flag are already set.
    #[tokio::test]
    async fn the_ticket_is_issued_inside_the_row_lock() {
        let rig = Rig::new(true);
        let op = rig.journal.begin_operation();
        op.scope(async {
            let entry = rig.open("inside", this_month());
            let sends = rig.journal.gate().snapshot().sends_started;
            let seen = Arc::new(Mutex::new(None));
            let (journal, backend, out) = (rig.journal.clone(), rig.backend.clone(), seen.clone());
            rig.backend.on_authorized(move || {
                let state = journal.lock();
                let memory = &state.intents["inside"];
                let flagged = state.operations.get(&memory.operation).is_some_and(|listed| {
                    listed.intents.iter().any(|e| e.client_order_id == "inside" && e.ticket_issued)
                });
                let facts = (
                    backend.row_held(),
                    memory.ticket_issued,
                    memory.tickets,
                    memory.authorization,
                    flagged,
                );
                drop(state);
                *out.lock().unwrap() = Some((facts, journal.gate().snapshot().sends_started));
            });
            let _guard = rig.journal.authorize_entry_send(&entry).await.unwrap();
            let ((held, issued, tickets, state, flagged), started) =
                seen.lock().unwrap().take().expect("the hook ran");
            assert!(held && issued && flagged, "{held} {issued} {flagged}");
            assert_eq!((tickets, state, started), (1, Authorization::Pending, sends + 1));
        })
        .await;
    }

    /// A failed ROLLBACK never hands off, and a transport start while the
    /// ROLLBACK is pending refuses.
    #[tokio::test]
    async fn failed_rollback_never_hands_off() {
        let rig = Rig::new(true);
        let op = rig.journal.begin_operation();
        op.scope(async {
            let entry = rig.open("rollback", this_month());
            rig.backend.push_authorize_fault(AuthorizeFault::RollbackFails);
            refused_with(rig.journal.authorize_entry_send(&entry).await, "rollback failed");
            assert!(rig.journal.lock().intents["rollback"].ticket_issued, "ticketed in decide");
            assert!(rig.transport("rollback").is_err(), "never consumable");
            assert!(rig.listed(&entry));
            rig.journal.finish_failed(&entry).await;
            let outcome = rig.outcome("rollback").unwrap();
            assert!(outcome.not_sent && !outcome.is_uncertain(), "{outcome:?}");
            assert!(!rig.listed(&entry));
            assert_eq!(rig.journal.gate().snapshot().open_incidents, 0, "no uncertain fence");

            let entry = rig.open("held", this_month());
            let hold = Arc::new(tokio::sync::Notify::new());
            rig.backend.push_authorize_fault(AuthorizeFault::HoldRollback(hold.clone()));
            let during = async {
                while !rig.backend.row_held() {
                    tokio::task::yield_now().await;
                }
                let refused = rig.transport("held");
                hold.notify_one();
                refused
            };
            let (result, during) = tokio::join!(rig.journal.authorize_entry_send(&entry), during);
            assert!(during.is_err(), "Pending is not consumable");
            let _guard = result.unwrap();
            rig.transport("held").unwrap();
        })
        .await;
    }

    /// The call's future dropped before the row (Armed) and during the
    /// ROLLBACK (Pending): proven unsent, grant revoked.
    #[tokio::test]
    async fn a_cancelled_authorization_is_proven_unsent() {
        let rig = Rig::new(true);
        let op = rig.journal.begin_operation();
        op.scope(async {
            for (id, fault) in [
                ("armed", AuthorizeFault::HoldBeforeRow(Arc::new(tokio::sync::Notify::new()))),
                ("pending", AuthorizeFault::HoldRollback(Arc::new(tokio::sync::Notify::new()))),
            ] {
                let entry = rig.open(id, this_month());
                rig.backend.push_authorize_fault(fault);
                let attempt = tokio::time::timeout(
                    Duration::from_millis(50),
                    rig.journal.authorize_entry_send(&entry),
                )
                .await;
                assert!(attempt.is_err(), "{id}: cancelled at its await");
                assert!(rig.listed(&entry), "{id}");
                assert_eq!(rig.authorization(id), Authorization::None, "{id}");
                assert!(rig.journal.lock().intents[id].grant.is_none(), "{id}");
                assert!(rig.transport(id).is_err(), "{id}");
            }
        })
        .await;
    }

    /// A `SendAuthorization` dropped while still `Ready` never reached the
    /// transport: proven unsent, and its failed outcome is `not_sent`.
    #[tokio::test]
    async fn a_dropped_ready_authorization_is_proven_unsent() {
        let rig = Rig::new(true);
        let op = rig.journal.begin_operation();
        op.scope(async {
            let entry = rig.open("dropped", this_month());
            let guard = rig.journal.authorize_entry_send(&entry).await.unwrap();
            assert!(!rig.listed(&entry));
            drop(guard);
            assert!(rig.listed(&entry));
            assert_eq!(rig.authorization("dropped"), Authorization::None);
            assert!(rig.transport("dropped").is_err());
            rig.journal.finish_failed(&entry).await;
            let outcome = rig.outcome("dropped").unwrap();
            assert!(outcome.not_sent && !outcome.is_uncertain(), "{outcome:?}");
        })
        .await;
    }

    /// Failure finalization classifies an authorization in progress at once:
    /// Armed, Pending and Ready end `not_sent` with no uncertain fence; Taken
    /// keeps the ticket rule; a guard dropped after it changes nothing.
    #[tokio::test]
    async fn finalization_classifies_an_authorization_in_progress() {
        let rig = Rig::new(true);
        let op = rig.journal.begin_operation();
        op.scope(async {
            // Armed: held before the row, outcome persistence failing.
            let entry = rig.open("fin-armed", this_month());
            let hold = Arc::new(tokio::sync::Notify::new());
            rig.backend.push_authorize_fault(AuthorizeFault::HoldBeforeRow(hold.clone()));
            let finish = async {
                while rig.authorization("fin-armed") != Authorization::Armed {
                    tokio::task::yield_now().await;
                }
                rig.backend.push_fault(JournalFault::Known);
                rig.journal.finish_failed(&entry).await;
                hold.notify_one();
            };
            let (result, ()) = tokio::join!(rig.journal.authorize_entry_send(&entry), finish);
            assert!(result.is_err());
            assert!(rig.listed(&entry), "listed while its not_sent is not durable");
            let memory = rig.journal.lock().intents["fin-armed"].outcome.clone().unwrap();
            assert!(memory.not_sent && !memory.is_uncertain());

            // Pending: finalized during the held ROLLBACK.
            let entry = rig.open("fin-pending", this_month());
            let hold = Arc::new(tokio::sync::Notify::new());
            rig.backend.push_authorize_fault(AuthorizeFault::HoldRollback(hold.clone()));
            // The outcome's write waits for the row the held ROLLBACK keeps:
            // classify first, release the ROLLBACK, then write.
            let finish = async {
                while rig.authorization("fin-pending") != Authorization::Pending {
                    tokio::task::yield_now().await;
                }
                let batch = rig.journal.register_failed_own(&entry);
                hold.notify_one();
                if let Some(batch) = batch {
                    rig.journal.commit_outcome(&entry, &batch).await;
                }
            };
            let (result, ()) = tokio::join!(rig.journal.authorize_entry_send(&entry), finish);
            refused_with(result, "ending was registered");
            assert!(rig.outcome("fin-pending").unwrap().not_sent);

            // Ready: finalized before the transport.
            let entry = rig.open("fin-ready", this_month());
            let guard = rig.journal.authorize_entry_send(&entry).await.unwrap();
            rig.journal.finish_failed(&entry).await;
            assert!(rig.outcome("fin-ready").unwrap().not_sent);
            assert!(rig.transport("fin-ready").is_err());
            drop(guard);
            assert!(!rig.listed(&entry), "the drop after finalization changes nothing");

            // Taken: possibly sent.
            let entry = rig.open("fin-taken", this_month());
            let _guard = rig.journal.authorize_entry_send(&entry).await.unwrap();
            rig.transport("fin-taken").unwrap();
            rig.journal.finish_failed(&entry).await;
            assert!(rig.outcome("fin-taken").unwrap().is_uncertain());
            assert_eq!(rig.journal.gate().snapshot().open_incidents, 1, "the taken one's fence");
        })
        .await;
    }

    /// An operation ending with an untaken `Ready` writes `not_sent`.
    #[tokio::test]
    async fn teardown_with_an_untaken_authorization_is_not_sent() {
        let rig = Rig::new(true);
        let op = rig.journal.begin_operation();
        let entry = op
            .scope(async {
                let entry = rig.open("teardown", this_month());
                std::mem::forget(rig.journal.authorize_entry_send(&entry).await.unwrap());
                entry
            })
            .await;
        drop(op);
        let memory = rig.journal.lock().intents["teardown"].outcome.clone().unwrap();
        assert!(memory.not_sent, "{memory:?}");
        assert!(rig.listed(&entry));
    }

    /// Refusals with their outcome held keep the intent excluded at once;
    /// a fresh entry is authorized meanwhile.
    #[tokio::test]
    async fn refused_intent_never_blocks_its_retry() {
        let rig = Rig::new(true);
        let op = rig.journal.begin_operation();
        op.scope(async {
            let first = rig.open("first", this_month());
            rig.backend.push_authorize_fault(AuthorizeFault::BeforeDecide);
            assert!(rig.journal.authorize_entry_send(&first).await.is_err());
            rig.backend.push_fault(JournalFault::Known);
            rig.journal.finish_failed(&first).await;
            assert!(rig.listed(&first), "its not_sent is not durable yet");
            let retry = rig.open("retry", this_month());
            let _guard = rig.journal.authorize_entry_send(&retry).await.unwrap();
            rig.transport("retry").unwrap();
        })
        .await;
    }

    /// The set: bounded, refusal to insert past it fences, re-marking a
    /// member is idempotent, and retirement reads the acknowledged batch even
    /// with the intent's memory gone.
    #[tokio::test]
    async fn the_proven_unsent_set_is_bounded_and_retires_by_batch() {
        let rig = Rig::new(true);
        let op = rig.journal.begin_operation();
        op.scope(async {
            let mut entries = Vec::new();
            for n in 0..PROVEN_UNSENT_CAPACITY {
                let id = format!("full-{n}");
                let entry = rig.open(&id, this_month());
                rig.backend.push_authorize_fault(AuthorizeFault::BeforeDecide);
                assert!(rig.journal.authorize_entry_send(&entry).await.is_err());
                entries.push(entry);
            }
            assert_eq!(rig.journal.proven_unsent().len(), PROVEN_UNSENT_CAPACITY);
            assert!(!rig.journal.gate().snapshot().fenced);
            // Re-marking a member while full: idempotent, no fence.
            {
                let (mut gate, mut state) = rig.journal.lock_both();
                assert!(OrderJournal::mark_proven_unsent(&mut gate, &mut state, "full-0").is_none());
            }
            let over = rig.open("over", this_month());
            rig.backend.push_authorize_fault(AuthorizeFault::BeforeDecide);
            assert!(rig.journal.authorize_entry_send(&over).await.is_err());
            assert!(!rig.listed(&over), "not inserted past the bound");
            assert!(rig.journal.gate().snapshot().fenced, "and the journal fences");
            assert!(rig.journal.lock().intents["over"].proven_unsent, "still not_sent");
            // Retirement from an acknowledged batch with the memory gone.
            let gone = &entries[0];
            let mut batch = rig.journal.lock().intents["full-0"].batch();
            batch.outcome = Some(OutcomeRow { not_sent: true, ..OutcomeRow::default() });
            rig.journal.lock().intents.remove("full-0");
            OrderJournal::landed(&mut rig.journal.lock(), "full-0", &batch);
            assert!(!rig.listed(gone));
        })
        .await;
    }

    /// The authorization's five statements are counted on the journal and on
    /// its operation, authorized or refused, beside the strict commit's.
    #[tokio::test]
    async fn the_authorization_counts_its_statements() {
        let rig = Rig::new(true);
        let op = rig.journal.begin_operation();
        op.scope(async {
            for (id, refuse) in [("counted-ok", false), ("counted-refused", true)] {
                let entry = rig.open(id, this_month());
                if refuse {
                    rig.backend.push_authorize_fault(AuthorizeFault::RollbackFails);
                }
                let before = rig.journal.statements_total();
                let operation_before = op.journal_statements();
                let result = rig.journal.authorize_entry_send(&entry).await;
                assert_eq!(result.is_err(), refuse, "{id}");
                let strict = rig.backend.commits().last().unwrap().statements();
                assert_eq!(
                    rig.journal.statements_total() - before,
                    u64::from(strict + AUTHORIZATION_STATEMENTS),
                    "{id}"
                );
                assert_eq!(
                    op.journal_statements() - operation_before,
                    strict + AUTHORIZATION_STATEMENTS,
                    "{id}: the operation's count too"
                );
            }
        })
        .await;
    }

    /// A grant refused after the strict commit landed (the counter
    /// exhausted): proven unsent, with the outcome's write held.
    #[tokio::test]
    async fn a_refused_grant_after_the_strict_commit_is_proven_unsent() {
        let rig = Rig::new(true);
        let op = rig.journal.begin_operation();
        op.scope(async {
            let entry = rig.open("no-grant", this_month());
            rig.journal.exhaust_grants();
            let refused = rig.journal.authorize_entry_send(&entry).await;
            assert!(matches!(refused, Err(SendRefusal::NotSent(_))));
            assert!(rig.backend.row("no-grant").is_some_and(|row| row.intent.is_some()), "landed");
            assert!(rig.listed(&entry));
            rig.backend.push_fault(JournalFault::Known);
            rig.journal.finish_failed(&entry).await;
            assert!(rig.listed(&entry), "kept while its not_sent is not durable");
            let held = rig.journal.lock().intents["no-grant"].outcome.clone().unwrap();
            assert!(held.not_sent && !held.is_uncertain());
        })
        .await;
    }

    /// Alternating refusals and authorizations never wedge.
    #[tokio::test]
    async fn repeated_authorizations_progress_after_refusals() {
        let rig = Rig::new(true);
        let op = rig.journal.begin_operation();
        op.scope(async {
            for n in 0..20 {
                let id = format!("round-{n}");
                let entry = rig.open(&id, this_month());
                if n % 2 == 0 {
                    rig.backend.push_authorize_fault(AuthorizeFault::BeforeDecide);
                    assert!(rig.journal.authorize_entry_send(&entry).await.is_err(), "{id}");
                    rig.journal.finish_failed(&entry).await;
                    assert!(rig.outcome(&id).unwrap().not_sent, "{id}");
                } else {
                    let _guard = rig.journal.authorize_entry_send(&entry).await.unwrap();
                    rig.transport(&id).unwrap();
                    rig.journal.finish_success(&entry, None).await;
                }
            }
            assert!(rig.journal.proven_unsent().is_empty(), "every refusal retired");
            assert_eq!(rig.backend.authorizations(), 20);
        })
        .await;
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig { cases: 64, ..Default::default() })]

        /// Generated interleavings on a multithreaded runtime: a memory or a
        /// database invalidator, after a random number of yields, against one
        /// authorization. Authorized ⇒ at its ticket, inside the critical
        /// section with the row held, the generation was the decision's and
        /// the row at the expected version: no invalidation preceded it.
        /// Refused ⇒ proven unsent (or nothing landed) and never sendable.
        #[test]
        fn interleaved_invalidators_never_precede_an_authorized_ticket(
            memory in proptest::bool::ANY,
            yields in 0_u32..6,
        ) {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2).enable_all().build().unwrap();
            runtime.block_on(async {
                let rig = Rig::new(true);
                let op = rig.journal.begin_operation();
                op.scope(async {
                    let entry = rig.open("race", this_month());
                    let g0 = rig.journal.gate().invalidity_marks().generation;
                    let at_ticket = Arc::new(Mutex::new(None));
                    let seen = at_ticket.clone();
                    rig.journal.on_entry_ticket(move |marks| {
                        *seen.lock().unwrap() = Some(marks.generation);
                    });
                    let version_seen = Arc::new(Mutex::new(None));
                    let (backend, out) = (rig.backend.clone(), version_seen.clone());
                    rig.backend.on_authorized(move || {
                        *out.lock().unwrap() = backend.accounting_version();
                    });
                    let (journal, backend) = (rig.journal.clone(), rig.backend.clone());
                    let invalidator = tokio::spawn(async move {
                        for _ in 0..yields {
                            tokio::task::yield_now().await;
                        }
                        if memory {
                            journal.gate().invalidate_for_test();
                        } else {
                            backend.bump_accounting_held().await;
                        }
                    });
                    let result = rig.journal.authorize_entry_send(&entry).await;
                    invalidator.await.unwrap();
                    match result {
                        Ok(_guard) => {
                            assert_eq!(*at_ticket.lock().unwrap(), Some(g0));
                            assert_eq!(*version_seen.lock().unwrap(), Some(11));
                        },
                        Err(_) => {
                            let landed = rig.backend.row("race").is_some_and(|row| row.intent.is_some());
                            assert!(rig.listed(&entry) || !landed);
                            assert!(rig.transport("race").is_err());
                        },
                    }
                })
                .await;
            });
        }
    }
}
