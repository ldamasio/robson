//! ADR-0056 step 8p-6, C-3: month K's publication after its first reset (8p
//! PLAN-r3 §6.6, C3-DESIGN-r5). No production caller until C-3a's boundary
//! tick composes it.
//!
//! [`publish`] runs under the month's system stream lock, never on a stream
//! suspended in this process. One read-only statement ([`VIEW`]) reads the
//! snapshot's pointers, the month's `monthly_state` tuple, the bound reset
//! and the system stream's last two events with the latest's apply receipt;
//! [`classify_publication`] decides one step, refusals first, heals before
//! appends:
//! - the first reset's append, heal or carry are `first_reset`'s;
//! - a recalibration is appended only on a month that carries the current
//!   publication exactly, so at most one publication is unapplied, always the
//!   pointer's, and only that one is healed: the month must carry exactly its
//!   predecessor's tuple and no apply receipt of it may exist;
//! - anything else (another writer's tuple, an unbound tail, a pointer past an
//!   unapplied reset) is refused and never healed or recalibrated away.
//!
//! Each recalibration apply is a guarded transaction on the exact pointer
//! that commits the projection and its receipt together, so after any crash
//! or lost answer the receipt alone says whether it was applied. Every write
//! here checks C-3 §1.7's durable suspension clause after the accounting
//! step. Crash point `BOUNDARY_AFTER_RECAL_APPEND`: after the recalibration's
//! `COMMIT`, before its apply.
use std::sync::{Mutex, PoisonError};

use chrono::{DateTime, Datelike as _, NaiveDate, SubsecRound as _, Utc};
use robson_eventlog::{
    append::append_event_tx, certificate::Participating, ActorType, EventEnvelope, EventLogError,
};
use robson_exec::order_journal::OrderJournal;
use robson_projector::apply::apply_capital_base_recalibration_participating;
use rust_decimal::Decimal;
use sqlx::{postgres::PgRow, PgPool, Postgres, Row as _, Transaction};
use tracing::Instrument as _;
use uuid::Uuid;

use super::{
    begin, bounded,
    first_reset::{self, Approved},
    io, recal_command_id, reset_command_id, Failure, ENVELOPE,
};
use crate::{
    balance_accounting::{AccountingRefusal, BalanceAccounting},
    circuit_breaker::CircuitBreaker,
    event_bus::DaemonEvent,
    event_streams::{EventStreams, MONTH_STREAM_PREFIX},
    ledger_connection::LedgerConnection,
    operation_observation::{job, Job},
    venue_ledger_store::{
        cash::{read_cash_state, CashQuery},
        definite_commit_rejection,
        settlement::CommissionAssets,
    },
};

/// The statement; `publication_view.sql` documents its parameters and row.
const VIEW: &str = include_str!("publication_view.sql");

/// The statement; `recal_guard.sql` documents its parameters.
const RECAL_GUARD: &str = concat!(
    include_str!("recal_guard.sql"),
    include_str!("digest.sql"),
    "SELECT l.state, l.revision, l.effective_basis, l.reset_revision, l.published_revision,
            l.published_basis, l.anchor_id, l.anchor_as_of, l.quote_b, l.downside_total,
            l.d_fills, l.d_flows, l.d_legs, l.evidence_hash,
            d.fills AS observed_fills, d.flows AS observed_flows, d.legs AS observed_legs,
            mr.boundary_reset_at AS month_reset_at, mr.capital_base AS month_base,
            mr.carried_risk AS month_risk,
            ($7::TEXT IS NULL OR EXISTS (SELECT 1 FROM public.projection_checkpoints c
             WHERE (c.projection_name, c.tenant_id, c.stream_key) = ($7, $1, $6))) AS receipted,
            NOT EXISTS (SELECT 1 FROM public.stream_suspensions u
             WHERE u.tenant_id = $1 AND u.stream_key = $6 AND u.cleared_at IS NULL) AS unsuspended
     FROM locked l CROSS JOIN boundary_digest d LEFT JOIN month_row mr ON TRUE",
);

/// The statement; `recal_apply_guard.sql` documents its parameters and row.
const APPLY_GUARD: &str = include_str!("recal_apply_guard.sql");

/// The publication pointer moved from revision $6 to $4 at basis $5, only
/// on the row the guard locked.
const POINTER: &str = "UPDATE public.boundary_snapshots SET published_revision = $4, \
    published_basis = $5 WHERE (tenant_id, venue_id, month) = ($1, $2, $3) \
    AND state = 'complete' AND revision = $4 AND published_revision = $6 \
    AND reset_revision IS NOT NULL";

/// A recalibration's apply receipt (C-3 §1.3), committed with its
/// projection: $1 its name, $2 the tenant, $3 the stream, $4 the event's seq.
const RECEIPT: &str = "INSERT INTO public.projection_checkpoints (projection_name, tenant_id, \
    stream_key, last_seq) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING RETURNING 1";

#[derive(Debug, thiserror::Error)]
pub(crate) enum Refusal {
    #[error("boundary publication refused: {0} is suspended")]
    Suspended(String),
    #[error(
        "boundary publication refused: the month's monthly_state is another writer's; it is \
         never healed or recalibrated away"
    )]
    Foreign,
    #[error("boundary publication refused: the system stream does not bind the publication: {0}")]
    Unbound(&'static str),
    #[error(
        "boundary publication refused: the pointer moved past the reset of revision {0} and \
         monthly_state carries no reset"
    )]
    NewerPointer(i32),
    #[error("boundary publication refused: the month has no snapshot row")]
    NoSnapshot,
    #[error(
        "boundary publication refused: the snapshot is {state} at revision {revision} published \
         at {published:?}, not complete at {expected} published at {pointer}"
    )]
    Stale {
        state: String,
        revision: i32,
        published: Option<i32>,
        expected: i32,
        pointer: i32,
    },
    #[error("boundary publication refused: revision {0} has no stored row")]
    NoRevision(i32),
    #[error("boundary publication refused: revision {0} cannot be represented exactly")]
    Inexact(i32),
    #[error(
        "boundary publication refused: revision {revision}'s inputs changed (stored digest \
         {stored:?}, observed {observed:?}); its durable reopen is C-4's, not wired here, so \
         nothing is appended and the month stays invalid"
    )]
    InputsChanged {
        revision: i32,
        stored: (i64, i64, i64),
        observed: (i64, i64, i64),
    },
    #[error(
        "boundary publication refused: E(B) is impaired, undefined or no longer revision {0}'s \
         quote_B; its durable reopen is C-4's, not wired here, so nothing is appended"
    )]
    CashChanged(i32),
    #[error("boundary publication refused: an event is already stored under the command id")]
    Duplicate,
    #[error(
        "boundary publication refused: {0} snapshot rows took the pointer where one was expected"
    )]
    Pointer(u64),
    #[error("boundary publication refused: the apply receipt {0} already exists")]
    Receipt(String),
    #[error(
        "boundary publication superseded: the pointer is at {0:?}, not the recalibration's \
         revision {1}; nothing older lands"
    )]
    Superseded(Option<i32>, i32),
    #[error("boundary publication refused: event {0} is not the pointer's recalibration")]
    NotTheEvent(Uuid),
}

/// The month a publication is about.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Scope<'a> {
    pub(crate) venue: &'a str,
    pub(crate) year: i32,
    pub(crate) number: u32,
}

impl Scope<'_> {
    fn recal(&self, revision: i32) -> Uuid {
        recal_command_id(self.venue, self.year, self.number, revision)
    }

    /// `boundary_publication:<venue>:<YYYY-MM>:`, the receipts' prefix.
    fn receipt_prefix(&self) -> String {
        format!(
            "boundary_publication:{}:{:04}-{:02}:",
            self.venue.replace(':', "_"),
            self.year,
            self.number
        )
    }

    /// The apply receipt's name of event `event_id` (C-3 §1.3).
    pub(crate) fn receipt(&self, event_id: Uuid) -> String {
        format!("{}{event_id}", self.receipt_prefix())
    }

    /// `boundary_revision:<venue>:<YYYY-MM>:<n>:<evidence_hash>`.
    fn evidence(&self, revision: i32, hash: &str) -> String {
        format!(
            "boundary_revision:{}:{:04}-{:02}:{revision}:{hash}",
            self.venue.replace(':', "_"),
            self.year,
            self.number
        )
    }

    /// The revision an evidence of this month names, if it is one.
    fn evidence_revision(&self, evidence: &str) -> Option<i32> {
        let prefix = format!(
            "boundary_revision:{}:{:04}-{:02}:",
            self.venue.replace(':', "_"),
            self.year,
            self.number
        );
        let (revision, hash) = evidence.strip_prefix(&prefix)?.split_once(':')?;
        let hex = hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        hex.then(|| revision.parse().ok()).flatten().filter(|n: &i32| *n > 0)
    }
}

/// The month's `monthly_state` tuple: reset time, base, carried risk.
pub(crate) type Month = (Option<DateTime<Utc>>, Option<Decimal>, Option<Decimal>);

/// A publication's expected projection (C-3 §1.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Tuple {
    pub(crate) reset_at: DateTime<Utc>,
    pub(crate) base: Decimal,
    pub(crate) risk: Decimal,
}

impl Tuple {
    /// The month carries exactly this tuple (decimals compared by value).
    pub(crate) fn carried_by(&self, month: &Month) -> bool {
        *month == (Some(self.reset_at), Some(self.base), Some(self.risk))
    }
}

/// What an event on the system stream says, as far as a publication reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Body {
    Reset,
    Recal {
        previous: Decimal,
        new: Decimal,
        risk: Decimal,
        year: i32,
        month: u32,
        evidence: String,
    },
    Other,
}

impl Body {
    fn of(payload: serde_json::Value) -> Self {
        match serde_json::from_value::<robson_domain::Event>(payload) {
            Ok(robson_domain::Event::MonthBoundaryReset { .. }) => Self::Reset,
            Ok(robson_domain::Event::CapitalBaseRecalibrated {
                previous_capital_base,
                new_capital_base,
                carried_risk,
                evidence,
                month,
                year,
                ..
            }) => Self::Recal {
                previous: previous_capital_base,
                new: new_capital_base,
                risk: carried_risk,
                year,
                month,
                evidence,
            },
            _ => Self::Other,
        }
    }
}

/// One of the stream's last two events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tail {
    pub(crate) event_id: Uuid,
    pub(crate) command_id: Option<Uuid>,
    pub(crate) body: Body,
}

/// One row of [`VIEW`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct View {
    pub(crate) state: String,
    pub(crate) revision: i32,
    pub(crate) effective_basis: Option<Decimal>,
    pub(crate) reset_revision: Option<i32>,
    pub(crate) reset_basis: Option<Decimal>,
    pub(crate) published_revision: Option<i32>,
    pub(crate) published_basis: Option<Decimal>,
    pub(crate) reset_risk: Option<Decimal>,
    pub(crate) month: Month,
    pub(crate) events: i64,
    /// The bound reset events' ids and timestamps, in stream order.
    pub(crate) bound: Vec<(Uuid, DateTime<Utc>)>,
    /// The stream's last two events, latest first.
    pub(crate) tail: Vec<Tail>,
    /// The latest event's apply receipt exists.
    pub(crate) receipted: bool,
}

#[derive(serde::Deserialize)]
struct RawTail {
    event_id: Uuid,
    command_id: Option<Uuid>,
    payload: serde_json::Value,
}

impl View {
    fn decode(row: &PgRow) -> Result<Self, Failure> {
        let ids: Option<Vec<Uuid>> = row.try_get("bound_ids")?;
        let at: Option<Vec<DateTime<Utc>>> = row.try_get("bound_at")?;
        let tail: Option<serde_json::Value> = row.try_get("tail")?;
        let tail: Vec<RawTail> = match tail {
            Some(tail) => serde_json::from_value(tail)?,
            None => vec![],
        };
        Ok(Self {
            state: row.try_get("state")?,
            revision: row.try_get("revision")?,
            effective_basis: row.try_get("effective_basis")?,
            reset_revision: row.try_get("reset_revision")?,
            reset_basis: row.try_get("reset_basis")?,
            published_revision: row.try_get("published_revision")?,
            published_basis: row.try_get("published_basis")?,
            reset_risk: row.try_get("reset_risk")?,
            month: (
                row.try_get("month_reset_at")?,
                row.try_get("month_base")?,
                row.try_get("month_risk")?,
            ),
            events: row.try_get("events")?,
            bound: ids.unwrap_or_default().into_iter().zip(at.unwrap_or_default()).collect(),
            tail: tail
                .into_iter()
                .map(|raw| Tail {
                    event_id: raw.event_id,
                    command_id: raw.command_id,
                    body: Body::of(raw.payload),
                })
                .collect(),
            receipted: row.try_get("receipted")?,
        })
    }
}

/// The publication chain the stream binds (C-3 §1.1 rule 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Chain {
    pub(crate) reset_id: Uuid,
    pub(crate) reset: i32,
    pub(crate) pointer: i32,
    pub(crate) pointer_basis: Decimal,
    /// The pointer's event: the reset's, or its recalibration's.
    pub(crate) pointer_id: Uuid,
    /// C, the pointer's publication's tuple.
    pub(crate) current: Tuple,
    /// P, the publication's before it; `None` at the reset.
    pub(crate) predecessor: Option<Tuple>,
}

impl Chain {
    fn at_reset(&self) -> bool {
        self.pointer == self.reset
    }
}

/// What [`classify_publication`] decided the month owes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    NotDue,
    AppendReset {
        revision: i32,
    },
    HealReset {
        event_id: Uuid,
    },
    /// The pointer's one unapplied recalibration.
    HealRecal {
        chain: Chain,
    },
    /// Revision `revision` recalibrates a month carrying `chain`'s pointer.
    AppendRecal {
        revision: i32,
        basis: Decimal,
        chain: Chain,
    },
    Reflected {
        chain: Chain,
    },
}

/// The month's step from its view (C-3 §1.1), first matching rule wins.
pub(crate) fn classify_publication(row: Option<&View>, scope: &Scope<'_>) -> Result<Step, Refusal> {
    // 1
    let Some(row) = row else {
        return Ok(Step::NotDue);
    };
    let Some(reset) = row.reset_revision else {
        if row.state != "complete" {
            return Ok(Step::NotDue);
        }
        // 2, 3
        if row.month.0.is_some() {
            return Err(Refusal::Foreign);
        }
        return Ok(Step::AppendReset { revision: row.revision });
    };
    // 4
    let chain = bind(row, scope, reset)?;
    // 5
    let Some(reset_at) = row.month.0 else {
        return if chain.at_reset() {
            Ok(Step::HealReset { event_id: chain.reset_id })
        } else {
            Err(Refusal::NewerPointer(reset))
        };
    };
    // 6
    if reset_at != chain.current.reset_at {
        return Err(Refusal::Foreign);
    }
    // 7, 8, 8′
    let carried = chain.current.carried_by(&row.month) && (chain.at_reset() || row.receipted);
    if !carried {
        let unapplied = !row.receipted
            && chain.predecessor.is_some_and(|previous| previous.carried_by(&row.month));
        return if unapplied {
            Ok(Step::HealRecal { chain })
        } else {
            Err(Refusal::Foreign)
        };
    }
    // 9, 10
    if row.state == "complete" {
        if let Some(effective) = row.effective_basis {
            let basis = effective.max(Decimal::ZERO);
            if chain.current.base != basis && row.revision > chain.pointer {
                return Ok(Step::AppendRecal { revision: row.revision, basis, chain });
            }
        }
    }
    Ok(Step::Reflected { chain })
}

/// Rule 4: exactly one event bound to the recorded reset, the stream's last
/// event the pointer's, and past the reset the one before it its
/// predecessor's, with the chain's bases linked.
fn bind(row: &View, scope: &Scope<'_>, reset: i32) -> Result<Chain, Refusal> {
    let (reset_id, reset_at) = match (row.events, row.bound.as_slice()) {
        (1, [one]) => *one,
        _ => return Err(Refusal::Unbound("not exactly one event bound to the recorded reset")),
    };
    let (Some(pointer), Some(pointer_basis), Some(reset_basis), Some(reset_risk)) =
        (row.published_revision, row.published_basis, row.reset_basis, row.reset_risk)
    else {
        return Err(Refusal::Unbound("the reset is recorded without its pointer"));
    };
    let reset_tuple = Tuple {
        reset_at,
        base: reset_basis,
        risk: reset_risk,
    };
    let Some(latest) = row.tail.first() else {
        return Err(Refusal::Unbound("the system stream is empty"));
    };
    if pointer == reset {
        if latest.event_id != reset_id || pointer_basis != reset_basis {
            return Err(Refusal::Unbound("the stream's last event is not the pointer's reset"));
        }
        return Ok(Chain {
            reset_id,
            reset,
            pointer,
            pointer_basis,
            pointer_id: reset_id,
            current: reset_tuple,
            predecessor: None,
        });
    }
    if pointer < reset {
        return Err(Refusal::Unbound("the pointer is before the reset"));
    }
    let Some((previous_base, new, risk)) = recal_of(latest, scope, pointer) else {
        return Err(Refusal::Unbound("the stream's last event is not the pointer's recalibration"));
    };
    if new != pointer_basis {
        return Err(Refusal::Unbound("the pointer's recalibration carries another basis"));
    }
    let Some(second) = row.tail.get(1) else {
        return Err(Refusal::Unbound("the pointer's recalibration has no predecessor"));
    };
    let predecessor = if second.event_id == reset_id {
        reset_tuple
    } else {
        let Body::Recal { evidence, .. } = &second.body else {
            return Err(Refusal::Unbound(
                "the predecessor is neither the reset nor a recalibration",
            ));
        };
        let q = scope
            .evidence_revision(evidence)
            .filter(|q| *q > reset && *q < pointer)
            .ok_or(Refusal::Unbound("the predecessor names no earlier revision"))?;
        let (_, base, risk) = recal_of(second, scope, q)
            .ok_or(Refusal::Unbound("the predecessor is not its revision's recalibration"))?;
        Tuple { reset_at, base, risk }
    };
    if previous_base != predecessor.base {
        return Err(Refusal::Unbound("the recalibration does not follow its predecessor's base"));
    }
    Ok(Chain {
        reset_id,
        reset,
        pointer,
        pointer_basis,
        pointer_id: latest.event_id,
        current: Tuple { reset_at, base: new, risk },
        predecessor: Some(predecessor),
    })
}

/// `(previous, new, risk)` of `event` when it is this month's recalibration
/// of revision `revision` under its exact command id.
fn recal_of(event: &Tail, scope: &Scope<'_>, revision: i32) -> Option<(Decimal, Decimal, Decimal)> {
    let Body::Recal {
        previous,
        new,
        risk,
        year,
        month,
        evidence,
    } = &event.body
    else {
        return None;
    };
    let bound = event.command_id == Some(scope.recal(revision))
        && (*year, *month) == (scope.year, scope.number)
        && scope.evidence_revision(evidence) == Some(revision);
    bound.then_some((*previous, *new, *risk))
}

/// What a publication step did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Nothing is owed yet.
    NotDue,
    ResetAppended,
    ResetHealed,
    RecalAppended(i32),
    RecalHealed(i32),
    /// The month carries the pointer's publication.
    Reflected,
}

impl Outcome {
    /// The month's first reset is applied: the breaker reconciliation and
    /// the broadcast read this, whichever path applied it.
    pub(crate) fn applied(self) -> bool {
        !matches!(self, Self::NotDue)
    }
}

/// A publication's outcome and the month's published basis after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Publication {
    pub(crate) outcome: Outcome,
    pub(crate) basis: Option<Decimal>,
}

/// Month `month`'s publication step under its stream lock (C-3 §1.1). C-3a
/// loads the persisted suspensions before the first call.
pub(crate) async fn publish(
    pool: &PgPool,
    accounting: &BalanceAccounting,
    streams: &EventStreams,
    journal: &OrderJournal,
    month: NaiveDate,
    now: DateTime<Utc>,
    assets: &[CommissionAssets<'_>],
) -> Result<Publication, Failure> {
    let b = first_reset::boundary(month)?;
    if now < b {
        return Err(first_reset::Refusal::Early(now).into());
    }
    let scope = Scope {
        venue: accounting.venue.as_str(),
        year: month.year(),
        number: month.month(),
    };
    let stream = format!("{MONTH_STREAM_PREFIX}{:04}-{:02}", scope.year, scope.number);
    let _stream = streams.lock(&stream).await;
    if streams.is_suspended(&stream) {
        return Err(Refusal::Suspended(stream).into());
    }
    let reset_command = reset_command_id(scope.venue, scope.year, scope.number);
    let row = view(pool, accounting, &scope, month, &stream, reset_command).await?;
    let done = |outcome, basis| Ok(Publication { outcome, basis });
    match classify_publication(row.as_ref(), &scope)? {
        Step::NotDue => done(Outcome::NotDue, None),
        Step::Reflected { chain } => done(Outcome::Reflected, Some(chain.pointer_basis)),
        Step::AppendReset { revision } => {
            let reset = first_reset::Reset {
                month,
                revision,
                stream: &stream,
                command: reset_command,
                now,
                assets,
            };
            let event_id = first_reset::append(pool, accounting, &reset).await?;
            first_reset::apply(
                pool,
                accounting,
                streams,
                journal,
                month,
                &stream,
                reset_command,
                event_id,
            )
            .await?;
            let basis = row.and_then(|row| row.effective_basis).map(|e| e.max(Decimal::ZERO));
            done(Outcome::ResetAppended, basis)
        },
        Step::HealReset { event_id } => {
            first_reset::apply(
                pool,
                accounting,
                streams,
                journal,
                month,
                &stream,
                reset_command,
                event_id,
            )
            .await?;
            healed(scope.venue, event_id, month);
            done(Outcome::ResetHealed, row.and_then(|row| row.published_basis))
        },
        Step::HealRecal { chain } => {
            let predecessor = chain.predecessor.ok_or(Refusal::Unbound("no predecessor"))?;
            let target = Target {
                month,
                stream: &stream,
                event_id: chain.pointer_id,
                revision: chain.pointer,
                predecessor,
                current: chain.current,
            };
            apply_recal(pool, accounting, streams, journal, &scope, reset_command, &target).await?;
            healed(scope.venue, chain.pointer_id, month);
            done(Outcome::RecalHealed(chain.pointer), Some(chain.pointer_basis))
        },
        Step::AppendRecal { revision, chain, .. } => {
            let recal = Recal {
                month,
                revision,
                stream: &stream,
                now,
                assets,
                chain,
                pointer_receipt: (!chain.at_reset()).then(|| scope.receipt(chain.pointer_id)),
            };
            let appended = append_recal(pool, accounting, &scope, &recal).await?;
            let target = Target {
                month,
                stream: &stream,
                event_id: appended.event_id,
                revision,
                predecessor: chain.current,
                current: Tuple {
                    reset_at: chain.current.reset_at,
                    base: appended.basis,
                    risk: appended.risk,
                },
            };
            apply_recal(pool, accounting, streams, journal, &scope, reset_command, &target).await?;
            done(Outcome::RecalAppended(revision), Some(appended.basis))
        },
    }
}

fn healed(venue: &str, event_id: Uuid, month: NaiveDate) {
    crate::metrics::observe_boundary_publication_heal(venue);
    // Durable evidence is the pointer, the receipt and monthly_state; this
    // logs which stored event the heal replayed.
    tracing::warn!(%event_id, %month, "Boundary publication healed: its stored event applied");
}

/// [`VIEW`], one read-only statement on the pool within the client deadline.
async fn view(
    pool: &PgPool,
    accounting: &BalanceAccounting,
    scope: &Scope<'_>,
    month: NaiveDate,
    stream: &str,
    reset_command: Uuid,
) -> Result<Option<View>, Failure> {
    let read = async {
        let row = sqlx::query(VIEW)
            .bind(accounting.tenant_id)
            .bind(scope.venue)
            .bind(month)
            .bind(scope.year as i16)
            .bind(scope.number as i16)
            .bind(stream)
            .bind(reset_command)
            .bind(scope.receipt_prefix())
            .fetch_optional(pool)
            .instrument(io(1))
            .await?;
        row.as_ref().map(View::decode).transpose()
    };
    bounded(read).await
}

/// One recalibration append's inputs.
pub(crate) struct Recal<'a> {
    pub(crate) month: NaiveDate,
    /// n, the revision the view found complete past the pointer.
    pub(crate) revision: i32,
    pub(crate) stream: &'a str,
    pub(crate) now: DateTime<Utc>,
    pub(crate) assets: &'a [CommissionAssets<'a>],
    /// The chain the view bound: the pointer and the tuple C the month must
    /// carry.
    pub(crate) chain: Chain,
    /// The pointer's recalibration's receipt name, past the reset.
    pub(crate) pointer_receipt: Option<String>,
}

/// One row of [`RECAL_GUARD`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecalGuardRow {
    pub(crate) state: String,
    pub(crate) revision: i32,
    pub(crate) effective_basis: Option<Decimal>,
    pub(crate) reset_revision: Option<i32>,
    pub(crate) published_revision: Option<i32>,
    pub(crate) published_basis: Option<Decimal>,
    pub(crate) anchor: Option<(Uuid, DateTime<Utc>)>,
    pub(crate) quote_b: Option<Decimal>,
    pub(crate) downside_total: Option<Decimal>,
    pub(crate) stored: Option<(i64, i64, i64)>,
    pub(crate) evidence_hash: Option<String>,
    pub(crate) observed: (i64, i64, i64),
    pub(crate) month: Month,
    pub(crate) receipted: bool,
    pub(crate) unsuspended: bool,
}

impl RecalGuardRow {
    fn decode(row: &PgRow) -> Result<Self, sqlx::Error> {
        let anchor_id: Option<Uuid> = row.try_get("anchor_id")?;
        let anchor_as_of: Option<DateTime<Utc>> = row.try_get("anchor_as_of")?;
        let d_fills: Option<i64> = row.try_get("d_fills")?;
        let d_flows: Option<i64> = row.try_get("d_flows")?;
        let d_legs: Option<i64> = row.try_get("d_legs")?;
        Ok(Self {
            state: row.try_get("state")?,
            revision: row.try_get("revision")?,
            effective_basis: row.try_get("effective_basis")?,
            reset_revision: row.try_get("reset_revision")?,
            published_revision: row.try_get("published_revision")?,
            published_basis: row.try_get("published_basis")?,
            anchor: anchor_id.zip(anchor_as_of),
            quote_b: row.try_get("quote_b")?,
            downside_total: row.try_get("downside_total")?,
            stored: d_fills.zip(d_flows).zip(d_legs).map(|((f, w), l)| (f, w, l)),
            evidence_hash: row.try_get("evidence_hash")?,
            observed: (
                row.try_get("observed_fills")?,
                row.try_get("observed_flows")?,
                row.try_get("observed_legs")?,
            ),
            month: (
                row.try_get("month_reset_at")?,
                row.try_get("month_base")?,
                row.try_get("month_risk")?,
            ),
            receipted: row.try_get("receipted")?,
            unsuspended: row.try_get("unsuspended")?,
        })
    }
}

/// What the recalibration guard approved for revision n.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecalApproved {
    pub(crate) reset: Approved,
    pub(crate) evidence_hash: String,
}

/// The guard's row (C-3 §1.2): no open durable suspension; K complete at
/// exactly revision n, its reset recorded and its pointer still the view's;
/// the pointer's recalibration receipted (past the reset) and the month
/// carrying exactly C; revision n stored with the observed digest and an
/// exact basis.
pub(crate) fn qualify_recal(
    rows: &[RecalGuardRow],
    recal: &Recal<'_>,
) -> Result<RecalApproved, Refusal> {
    let [row] = rows else {
        return Err(Refusal::NoSnapshot);
    };
    if !row.unsuspended {
        return Err(Refusal::Suspended(recal.stream.to_string()));
    }
    let n = recal.revision;
    let (pointer, basis) = (recal.chain.pointer, recal.chain.pointer_basis);
    if row.state != "complete"
        || row.revision != n
        || row.reset_revision.is_none()
        || row.published_revision != Some(pointer)
        || row.published_basis != Some(basis)
    {
        return Err(Refusal::Stale {
            state: row.state.clone(),
            revision: row.revision,
            published: row.published_revision,
            expected: n,
            pointer,
        });
    }
    if !row.receipted || !recal.chain.current.carried_by(&row.month) {
        return Err(Refusal::Foreign);
    }
    let (Some(effective), Some(anchor), Some(quote_b), Some(risk), Some(stored), Some(hash)) = (
        row.effective_basis,
        row.anchor,
        row.quote_b,
        row.downside_total,
        row.stored,
        row.evidence_hash.clone(),
    ) else {
        return Err(Refusal::NoRevision(n));
    };
    if stored != row.observed {
        return Err(Refusal::InputsChanged {
            revision: n,
            stored,
            observed: row.observed,
        });
    }
    let new = effective.max(Decimal::ZERO);
    let exact = |amount: Decimal| {
        amount.normalize().scale() <= 8 && amount.abs() < Decimal::from(10_i64.pow(12))
    };
    if !exact(new) || !exact(risk) {
        return Err(Refusal::Inexact(n));
    }
    Ok(RecalApproved {
        reset: Approved {
            revision: n,
            basis: new,
            risk,
            anchor,
            quote_b,
        },
        evidence_hash: hash,
    })
}

/// What an append committed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Appended {
    pub(crate) event_id: Uuid,
    pub(crate) basis: Decimal,
    pub(crate) risk: Decimal,
}

/// The recalibration's append transaction within the client deadline
/// (C-3 §1.2): committed only with the event and the pointer, rolled back on
/// any refusal, its connection retired raw when it ends unfinished.
pub(crate) async fn append_recal(
    pool: &PgPool,
    accounting: &BalanceAccounting,
    scope: &Scope<'_>,
    recal: &Recal<'_>,
) -> Result<Appended, Failure> {
    job(
        Job::BoundaryRecal,
        bounded(append_recal_transaction(pool, accounting, scope, recal)),
    )
    .await
}

async fn append_recal_transaction(
    pool: &PgPool,
    accounting: &BalanceAccounting,
    scope: &Scope<'_>,
    recal: &Recal<'_>,
) -> Result<Appended, Failure> {
    let mut held = LedgerConnection::new(pool.acquire().await?);
    let (mut tx, key) = begin(&mut held).await?;
    // A certified month has its accounting row (the cutover wrote it):
    // without it the step would serialize nothing.
    accounting
        .advance_participating(&mut tx, &key)
        .await?
        .ok_or(AccountingRefusal::NoAccountingRow)?;
    let decided = guarded_recal(&mut tx, &key, accounting, scope, recal).await?;
    match decided {
        Ok(_) => tx.commit().instrument(io(3)).await?,
        Err(_) => tx.rollback().instrument(io(4)).await?,
    }
    held.finished = true;
    let appended = decided?;
    robson_exec::crash_point!(BOUNDARY_AFTER_RECAL_APPEND);
    Ok(appended)
}

/// The guard, `E(B)`, the append and the pointer on the append's
/// transaction. A qualification refusal is `Ok(Err)`, for the caller to roll
/// back; a database error is `Err`, and the connection is retired.
async fn guarded_recal(
    tx: &mut Transaction<'_, Postgres>,
    _key: &Participating,
    accounting: &BalanceAccounting,
    scope: &Scope<'_>,
    recal: &Recal<'_>,
) -> Result<Result<Appended, Refusal>, Failure> {
    let tenant = accounting.tenant_id;
    let rows = sqlx::query(RECAL_GUARD)
        .bind(tenant)
        .bind(scope.venue)
        .bind(recal.month)
        .bind(scope.year as i16)
        .bind(scope.number as i16)
        .bind(recal.stream)
        .bind(recal.pointer_receipt.as_deref())
        .fetch_all(&mut **tx)
        .instrument(io(1))
        .await?;
    let rows = rows.iter().map(RecalGuardRow::decode).collect::<Result<Vec<_>, _>>()?;
    let approved = match qualify_recal(&rows, recal) {
        Ok(approved) => approved,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let query = CashQuery {
        tenant_id: tenant,
        venue: &accounting.venue,
        t: first_reset::boundary(recal.month)?,
        now: recal.now,
        assets: recal.assets,
    };
    let cash = read_cash_state(tx, &query).instrument(io(1)).await?;
    if first_reset::qualify_cash(&approved.reset, &cash).is_err() {
        return Ok(Err(Refusal::CashChanged(recal.revision)));
    }
    let n = recal.revision;
    let event = robson_domain::Event::CapitalBaseRecalibrated {
        previous_capital_base: recal.chain.pointer_basis,
        new_capital_base: approved.reset.basis,
        wallet_balance: approved.reset.quote_b,
        carried_risk: approved.reset.risk,
        reason: "boundary_revision".to_string(),
        evidence: scope.evidence(n, &approved.evidence_hash),
        month: scope.number,
        year: scope.year,
        timestamp: recal.now.trunc_subsecs(6),
    };
    let payload = serde_json::to_value(&event)?;
    let stored = robson_eventlog::Event::new(tenant, recal.stream, event.event_type(), payload)
        .with_actor(ActorType::Daemon, Some("robsond".to_string()))
        .with_command_id(scope.recal(n));
    let event_id = match append_event_tx(&mut *tx, recal.stream, None, stored).await {
        Ok(event_id) => event_id,
        Err(EventLogError::IdempotentDuplicate(_)) => return Ok(Err(Refusal::Duplicate)),
        Err(error) => return Err(error.into()),
    };
    let written = sqlx::query(POINTER)
        .bind(tenant)
        .bind(scope.venue)
        .bind(recal.month)
        .bind(n)
        .bind(approved.reset.basis)
        .bind(recal.chain.pointer)
        .execute(&mut **tx)
        .instrument(io(1))
        .await?
        .rows_affected();
    if written != 1 {
        return Ok(Err(Refusal::Pointer(written)));
    }
    Ok(Ok(Appended {
        event_id,
        basis: approved.reset.basis,
        risk: approved.reset.risk,
    }))
}

/// One recalibration apply's target: the pointer's event and the tuples it
/// moves the month between.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Target<'a> {
    pub(crate) month: NaiveDate,
    pub(crate) stream: &'a str,
    pub(crate) event_id: Uuid,
    /// p, the event's revision: the pointer the guard requires.
    pub(crate) revision: i32,
    /// P, the tuple the month must carry before the apply.
    pub(crate) predecessor: Tuple,
    /// C, the tuple the apply makes the month carry.
    pub(crate) current: Tuple,
}

/// One row of [`APPLY_GUARD`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApplyGuardRow {
    pub(crate) published_revision: Option<i32>,
    pub(crate) published_basis: Option<Decimal>,
    pub(crate) reset_revision: Option<i32>,
    pub(crate) month: Month,
    pub(crate) receipted: bool,
    pub(crate) unsuspended: bool,
}

impl ApplyGuardRow {
    fn decode(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            published_revision: row.try_get("published_revision")?,
            published_basis: row.try_get("published_basis")?,
            reset_revision: row.try_get("reset_revision")?,
            month: (
                row.try_get("month_reset_at")?,
                row.try_get("month_base")?,
                row.try_get("month_risk")?,
            ),
            receipted: row.try_get("receipted")?,
            unsuspended: row.try_get("unsuspended")?,
        })
    }
}

/// What the apply guard decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Apply: the pointer is exactly the target's and the month carries P.
    Apply,
    /// Already applied: its receipt exists and the month carries C.
    Applied,
}

/// The apply guard's row (C-3 §1.3): no open durable suspension; the
/// pointer exactly the target's revision and basis with the reset recorded;
/// no receipt yet and the month carrying exactly P. With the receipt and C
/// carried it was applied; anything else is another writer's.
pub(crate) fn qualify_apply(
    row: Option<&ApplyGuardRow>,
    target: &Target<'_>,
) -> Result<Verdict, Refusal> {
    let Some(row) = row else {
        return Err(Refusal::NoSnapshot);
    };
    if !row.unsuspended {
        return Err(Refusal::Suspended(target.stream.to_string()));
    }
    if row.published_revision != Some(target.revision)
        || row.published_basis != Some(target.current.base)
        || row.reset_revision.is_none()
    {
        return Err(Refusal::Superseded(row.published_revision, target.revision));
    }
    if row.receipted {
        return if target.current.carried_by(&row.month) {
            Ok(Verdict::Applied)
        } else {
            Err(Refusal::Foreign)
        };
    }
    if !target.predecessor.carried_by(&row.month) {
        return Err(Refusal::Foreign);
    }
    Ok(Verdict::Apply)
}

/// A `COMMIT` sent whose answer was an error: it may have landed.
#[derive(Debug, thiserror::Error)]
#[error("the recalibration apply's COMMIT: {0}")]
struct CommitAnswer(sqlx::Error);

/// The guarded recalibration apply on a connection it owns, within the
/// client deadline (C-3 §1.3). A definite failure suspends the system stream
/// as the reset's apply does; one after which the `COMMIT` may have landed
/// retires the connection raw and a fresh view decides, never suspending; a
/// refused guard writes nothing.
pub(crate) async fn apply_recal(
    pool: &PgPool,
    accounting: &BalanceAccounting,
    streams: &EventStreams,
    journal: &OrderJournal,
    scope: &Scope<'_>,
    reset_command: Uuid,
    target: &Target<'_>,
) -> Result<(), Failure> {
    let mut failed_seq = None;
    let receipt = scope.receipt(target.event_id);
    let work = guarded_apply(pool, accounting, scope, target, &receipt, &mut failed_seq);
    match job(Job::BoundaryRecalApply, bounded(work)).await {
        Ok(applied) => Ok(applied?),
        Err(error) => {
            let message =
                format!("applying the month's recalibration {}: {error}", target.event_id);
            if apply_may_have_committed(error.as_ref()) {
                // The connection is retired. Only a fresh read finding the
                // receipt of this very event with C carried resolves it.
                let fresh =
                    view(pool, accounting, scope, target.month, target.stream, reset_command);
                if let Ok(Some(row)) = fresh.await {
                    let latest = row.tail.first().map(|tail| tail.event_id);
                    if latest == Some(target.event_id)
                        && row.receipted
                        && target.current.carried_by(&row.month)
                    {
                        return Ok(());
                    }
                }
                return Err(message.into());
            }
            if let Some(suspension) =
                streams.suspend(journal.gate(), target.stream, failed_seq, &message)
            {
                // The journal's retry loop writes it, uncounted, as 8p-2's.
                io(7).in_scope(|| {});
                journal.record_suspension(suspension);
            }
            Err(message.into())
        },
    }
}

async fn guarded_apply(
    pool: &PgPool,
    accounting: &BalanceAccounting,
    scope: &Scope<'_>,
    target: &Target<'_>,
    receipt: &str,
    failed_seq: &mut Option<i64>,
) -> Result<Result<(), Refusal>, Failure> {
    let mut held = LedgerConnection::new(pool.acquire().await?);
    let fetch = sqlx::query_as::<_, EventEnvelope>(ENVELOPE).bind(target.event_id);
    let envelope = fetch.fetch_one(held.connection()).instrument(io(1)).await?;
    if envelope.stream_key != target.stream
        || envelope.command_id != Some(scope.recal(target.revision))
    {
        held.finished = true;
        return Ok(Err(Refusal::NotTheEvent(target.event_id)));
    }
    *failed_seq = Some(envelope.seq);
    let envelope = &envelope;
    let (mut tx, key) = begin(&mut held).await?;
    // A certified month has its accounting row (the cutover wrote it):
    // without it the step would serialize nothing.
    accounting
        .advance_participating(&mut tx, &key)
        .await?
        .ok_or(AccountingRefusal::NoAccountingRow)?;
    let row = sqlx::query(APPLY_GUARD)
        .bind(accounting.tenant_id)
        .bind(scope.venue)
        .bind(target.month)
        .bind(scope.year as i16)
        .bind(scope.number as i16)
        .bind(receipt)
        .bind(target.stream)
        .fetch_optional(&mut *tx)
        .instrument(io(1))
        .await?;
    let row = row.as_ref().map(ApplyGuardRow::decode).transpose()?;
    match qualify_apply(row.as_ref(), target) {
        Ok(Verdict::Apply) => {},
        Ok(Verdict::Applied) => {
            tx.rollback().instrument(io(4)).await?;
            held.finished = true;
            return Ok(Ok(()));
        },
        Err(refusal) => {
            tx.rollback().instrument(io(4)).await?;
            held.finished = true;
            return Ok(Err(refusal));
        },
    }
    apply_capital_base_recalibration_participating(&mut tx, &key, envelope).await?;
    let written = sqlx::query(RECEIPT)
        .bind(receipt)
        .bind(accounting.tenant_id)
        .bind(target.stream)
        .bind(envelope.seq)
        .fetch_all(&mut *tx)
        .instrument(io(1))
        .await?
        .len();
    if written != 1 {
        tx.rollback().instrument(io(4)).await?;
        held.finished = true;
        return Ok(Err(Refusal::Receipt(receipt.to_string())));
    }
    tx.commit().instrument(io(3)).await.map_err(CommitAnswer)?;
    held.finished = true;
    Ok(Ok(()))
}

fn apply_may_have_committed(error: &(dyn std::error::Error + 'static)) -> bool {
    if error.is::<tokio::time::error::Elapsed>() {
        return true;
    }
    let Some(CommitAnswer(error)) = error.downcast_ref() else {
        return false;
    };
    !matches!(error, sqlx::Error::Database(database)
        if database.try_downcast_ref::<sqlx::postgres::PgDatabaseError>()
            .is_some_and(|pg| definite_commit_rejection(pg.severity(), pg.code())))
}

/// The breaker reconciliation and the broadcast (C-3 §1.4), in process
/// memory: the last month reconciled.
#[derive(Debug, Default)]
pub(crate) struct Reconciliation {
    reconciled: Mutex<Option<NaiveDate>>,
}

impl Reconciliation {
    /// Once per process, for the current UTC month of `now` only, after any
    /// outcome with the reset applied: clears a MonthlyHalt latched before
    /// B, never one of the new month, and returns the one
    /// `MonthBoundaryProcessed` to broadcast.
    pub(crate) async fn reconcile(
        &self,
        breaker: &CircuitBreaker,
        month: NaiveDate,
        now: DateTime<Utc>,
        publication: &Publication,
    ) -> Option<DaemonEvent> {
        let basis = publication.basis.filter(|_| publication.outcome.applied())?;
        let current = now.date_naive().with_day(1)?;
        if month != current {
            return None;
        }
        {
            let mut reconciled = self.reconciled.lock().unwrap_or_else(PoisonError::into_inner);
            if *reconciled == Some(month) {
                return None;
            }
            *reconciled = Some(month);
        }
        let b = first_reset::boundary(month).ok()?;
        if breaker.reset_latched_before(b).await.is_some() {
            tracing::info!(%month, "Boundary reconciliation cleared the previous month's halt");
        }
        Some(DaemonEvent::MonthBoundaryProcessed {
            year: month.year(),
            month: month.month(),
            capital_base: basis,
        })
    }
}

/// Engine capital after a publication (C-3 §1.5): one balance snapshot of
/// the current month through 8l-8's reader (the `CapitalObservation`
/// operation), then `sync_from_snapshot`; an invalid month never moves the
/// capital. Never a direct write of the engine's capital.
pub(crate) async fn sync_engine_capital<E, S>(
    manager: &crate::position_manager::PositionManager<E, S>,
) -> Option<Result<crate::position_manager::capital_owner::CapitalSync, String>>
where
    E: robson_exec::ExchangePort + 'static,
    S: robson_store::Store + 'static,
{
    manager.observe_balance_capital().await
}

#[cfg(test)]
#[path = "publication_tests.rs"]
mod tests;
