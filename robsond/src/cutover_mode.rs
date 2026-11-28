//! A balance-account daemon's mode (ADR-0056 step 8m-6; 8m PLAN-r4 §6.1,
//! §6.9 steps 1 and 5, §8 row 8m-6), decided once at startup and never
//! changed inside a process:
//! - [`read`], §6.9 step 1: the mode read, one statement in one READ ONLY
//!   snapshot over the tenant's `pending`/`complete` runs of the venue and the
//!   venue accounts of the scope (and of the tenant on the venue). No complete
//!   run is cutover mode; a complete run whose account is bound to it at this
//!   tenant, venue and scope is [`ModeRead::Certified`], awaiting its UID.
//!   Anything else (two runs of a state, a pending run beside the complete one,
//!   an account without its certificate, a run or account at another scope,
//!   tenant, run or UID) fails closed: the daemon must not start. A position
//!   account reads nothing and has no mode.
//! - [`ModeRead::qualify`], §6.9 step 5: a UID observed fresh in this process's
//!   epoch makes a certified venue ordinary pre-activation when it equals
//!   `venue_accounts.uid`, and read-only when it differs. Without one it does
//!   not qualify.
//! - [`CutoverMode::admits`]: the API's route policy, by exact method and route
//!   of `api::create_router` (checked against its source by a test). Every mode
//!   admits the GET routes; cutover adds the certify POST and F's `/recovery/*`
//!   POSTs; pre-activation adds 8l-5's cash re-anchor too; read-only admits
//!   GETs only. Every other request answers 409 with the mode's refusal before
//!   any work. None of the admitted routes sends a venue mutation, and the
//!   gate's `ReadOnly` refusal (PS-1) stays the choke point whatever the route.
//!
//! Nothing here touches the gate, the router or the daemon: the mode is a
//! value its caller applies. Dormant: no production caller before 8m-6's
//! startup and API wiring.
use axum::http::{Method, StatusCode};
use robson_exec::{gate::ReadOnlyReason, venue::AccountKind};
use sqlx::{Connection as _, PgPool};
use uuid::Uuid;

#[cfg(test)]
#[path = "cutover_mode_tests.rs"]
mod tests;

/// The most rows the read can return and still bind: at most one pending
/// and one complete run (the partial unique indexes of migrations 55 and
/// 56) and one account at the scope. Reaching the limit fails closed.
const LIMIT: usize = 8;

/// $1 tenant, $2 venue, $3 account scope. The tenant's pending and complete
/// runs of the venue, then the venue's accounts at the scope (any tenant)
/// or of the tenant (any scope).
const MODE: &str =
    "SELECT 'run' AS kind, r.state, r.cutover_id, r.tenant_id, r.account_scope, r.uid
    FROM public.venue_cutovers r
    WHERE (r.tenant_id, r.venue_id) = ($1, $2) AND r.state IN ('pending', 'complete')
UNION ALL
SELECT 'account', NULL, a.cutover_id, a.tenant_id, a.account_scope, a.uid
    FROM public.venue_accounts a
    WHERE a.venue_id = $2 AND (a.account_scope = $3 OR a.tenant_id = $1)
LIMIT 8";

/// One row of the mode read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Fact {
    pub(crate) kind: FactKind,
    pub(crate) cutover_id: Uuid,
    pub(crate) tenant_id: Uuid,
    pub(crate) account_scope: String,
    pub(crate) uid: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FactKind {
    Pending,
    Complete,
    Account,
}

/// Why the mode read binds no mode. Each one refuses the start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum BindingError {
    #[error("the mode read returned an unknown or malformed row")]
    Malformed,
    #[error("the mode read returned too many rows")]
    TooManyRows,
    #[error("more than one pending or complete cutover run")]
    DuplicateRun,
    #[error("a pending cutover run beside the complete one")]
    PendingBesideComplete,
    #[error("a venue account without a complete cutover run")]
    AccountWithoutCertificate,
    #[error("a complete cutover run without its venue account")]
    CompleteWithoutAccount,
    #[error("the complete cutover run certifies another account scope")]
    ScopeMismatch,
    #[error("the venue account is not the complete run's")]
    AccountMismatch,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ModeReadError {
    #[error("the mode read exceeded its two-second client deadline")]
    Timeout,
    #[error("the mode read failed: {0}")]
    Database(#[from] sqlx::Error),
    #[error("the mode read binds no mode: {0}")]
    Binding(#[from] BindingError),
}

/// The mode read of §6.9 step 1, for this process's epoch.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ModeRead {
    /// No complete run: cutover mode, final. `pending` is the open run.
    Cutover { pending: Option<Uuid> },
    /// A complete run with its account bound: ordinary once a fresh UID
    /// qualifies it (§6.9 step 5); refused as pre-activation until then.
    Certified {
        epoch_id: Uuid,
        cutover_id: Uuid,
        uid: String,
    },
}

/// A UID from an account observation of this process's epoch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FreshUid {
    epoch_id: Uuid,
    uid: String,
}

impl FreshUid {
    /// `None` for an empty UID: an observation without one shows no account.
    pub(crate) fn new(epoch_id: Uuid, uid: impl Into<String>) -> Option<Self> {
        let uid = uid.into();
        (!uid.is_empty()).then_some(Self { epoch_id, uid })
    }
}

/// Why a certified venue's mode is not qualified. Each one refuses the
/// start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum QualifyError {
    #[error("no account observation qualifies the certified venue")]
    Unobserved,
    #[error("the account observation is from another process epoch")]
    StaleObservation,
}

/// The process's mode, final.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CutoverMode {
    Cutover {
        pending: Option<Uuid>,
    },
    /// Ordinary mode, pre-activation (5a): its account is the bound one.
    PreActivation {
        cutover_id: Uuid,
    },
    /// Ordinary mode on another account than the bound one.
    ReadOnly {
        cutover_id: Uuid,
    },
}

/// Whether a venue has a mode: a balance account only. A position
/// account's startup and routes are unchanged.
pub(crate) fn applies(kind: AccountKind) -> bool {
    kind == AccountKind::BalanceAccount
}

/// The mode read: BEGIN (REPEATABLE READ, READ ONLY), the ledger's bounds,
/// the one statement and COMMIT, four statements and no write; nothing at
/// all for a position account.
pub(crate) async fn read(
    pool: &PgPool,
    kind: AccountKind,
    tenant: Uuid,
    venue: &str,
    scope: &str,
    epoch_id: Uuid,
) -> Result<Option<ModeRead>, ModeReadError> {
    if !applies(kind) {
        return Ok(None);
    }
    let read = async {
        let mut held = crate::ledger_connection::LedgerConnection::new(pool.acquire().await?);
        let mut tx = held
            .connection()
            .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .await?;
        sqlx::query(crate::balance_accounting::BOUNDS).execute(&mut *tx).await?;
        let rows: Vec<(String, Option<String>, Uuid, Uuid, String, String)> = sqlx::query_as(MODE)
            .bind(tenant)
            .bind(venue)
            .bind(scope)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        held.finished = true;
        Ok::<_, sqlx::Error>(rows)
    };
    let rows = tokio::time::timeout(std::time::Duration::from_secs(2), read)
        .await
        .map_err(|_| ModeReadError::Timeout)??;
    let facts = rows
        .into_iter()
        .map(|(kind, state, cutover_id, tenant_id, account_scope, uid)| {
            let kind = match (kind.as_str(), state.as_deref()) {
                ("run", Some("pending")) => FactKind::Pending,
                ("run", Some("complete")) => FactKind::Complete,
                ("account", None) => FactKind::Account,
                _ => return Err(BindingError::Malformed),
            };
            Ok(Fact {
                kind,
                cutover_id,
                tenant_id,
                account_scope,
                uid,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Some(bind(tenant, scope, epoch_id, &facts)?))
}

/// The mode the read's rows bind, or why they bind none.
pub(crate) fn bind(
    tenant: Uuid,
    scope: &str,
    epoch_id: Uuid,
    facts: &[Fact],
) -> Result<ModeRead, BindingError> {
    if facts.len() >= LIMIT {
        return Err(BindingError::TooManyRows);
    }
    let malformed = |fact: &Fact| {
        fact.uid.is_empty()
            || fact.account_scope.is_empty()
            || (fact.kind != FactKind::Account && fact.tenant_id != tenant)
    };
    if facts.iter().any(malformed) {
        return Err(BindingError::Malformed);
    }
    let of = |kind: FactKind| facts.iter().filter(move |fact| fact.kind == kind);
    let pending = of(FactKind::Pending).collect::<Vec<_>>();
    let complete = of(FactKind::Complete).collect::<Vec<_>>();
    let accounts = of(FactKind::Account).collect::<Vec<_>>();
    if pending.len() > 1 || complete.len() > 1 {
        return Err(BindingError::DuplicateRun);
    }
    let Some(run) = complete.first() else {
        if !accounts.is_empty() {
            return Err(BindingError::AccountWithoutCertificate);
        }
        return Ok(ModeRead::Cutover {
            pending: pending.first().map(|run| run.cutover_id),
        });
    };
    if !pending.is_empty() {
        return Err(BindingError::PendingBesideComplete);
    }
    if run.account_scope != scope {
        return Err(BindingError::ScopeMismatch);
    }
    match accounts.as_slice() {
        [] => Err(BindingError::CompleteWithoutAccount),
        [account]
            if account.tenant_id == tenant
                && account.account_scope == scope
                && account.cutover_id == run.cutover_id
                && account.uid == run.uid =>
        {
            Ok(ModeRead::Certified {
                epoch_id,
                cutover_id: run.cutover_id,
                uid: run.uid.clone(),
            })
        },
        _ => Err(BindingError::AccountMismatch),
    }
}

impl ModeRead {
    /// The gate's reason from the mode read on (§6.9 step 1), before the
    /// first venue request: a certified venue is refused as pre-activation
    /// until its UID qualifies it.
    pub(crate) fn gate_reason(&self) -> ReadOnlyReason {
        match self {
            Self::Cutover { .. } => ReadOnlyReason::Cutover,
            Self::Certified { .. } => ReadOnlyReason::PreActivation,
        }
    }

    /// The final mode. Cutover mode needs no observation and ignores one; a
    /// certified venue needs a UID observed in the read's epoch.
    pub(crate) fn qualify(self, observed: Option<FreshUid>) -> Result<CutoverMode, QualifyError> {
        match self {
            Self::Cutover { pending } => Ok(CutoverMode::Cutover { pending }),
            Self::Certified { epoch_id, cutover_id, uid } => {
                let observed = observed.ok_or(QualifyError::Unobserved)?;
                if observed.epoch_id != epoch_id {
                    return Err(QualifyError::StaleObservation);
                }
                Ok(if observed.uid == uid {
                    CutoverMode::PreActivation { cutover_id }
                } else {
                    CutoverMode::ReadOnly { cutover_id }
                })
            },
        }
    }
}

/// What a route of `api::create_router` does, for the mode policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RouteClass {
    /// A GET: reads, never a venue mutation.
    Read,
    /// `POST /venue/cutover/certify` (8m-4, 8m-5): venue reads and the
    /// certificate's own writes.
    Certify,
    /// F's `POST /recovery/disposition` and `/recovery/release`: journal
    /// decisions only, no venue request (C7 may need a release).
    Recovery,
    /// 8l-5's `POST /venue/cash-reanchor`: O1/O2 reads and the anchor.
    ReanchorCash,
    /// Every other route: trading, funding, income, capital and halts.
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verb {
    Get,
    Post,
    Delete,
}

/// Every route of `api::create_router`, with its method, the two cutover
/// routes included (`api/cutover.rs`). A test checks this table against the
/// router's source.
pub(crate) const ROUTES: [(Verb, &str, RouteClass); 31] = {
    use RouteClass::*;
    use Verb::*;
    [
        (Get, "/healthz", Read),
        (Get, "/readyz", Read),
        (Get, "/health", Read),
        (Get, "/status", Read),
        (Get, "/positions", Read),
        (Get, "/positions/:id", Read),
        (Get, "/metrics", Read),
        (Get, "/monthly-halt", Read),
        (Get, "/events", Read),
        (Get, "/events/history", Read),
        (Post, "/positions", Closed),
        (Post, "/entry/preview", Closed),
        (Delete, "/positions/:id", Closed),
        (Post, "/positions/:id/signal", Closed),
        (Post, "/queries/:id/approve", Closed),
        (Post, "/panic", Closed),
        (Post, "/monthly-halt", Closed),
        (Post, "/reconcile-close", Closed),
        (Post, "/income/:exchange_income_id/ack", Closed),
        (Post, "/funding/quote", Closed),
        (Post, "/funding/execute", Closed),
        (Post, "/funding/recover-spot-usdt-to-futures", Closed),
        (Get, "/funding/:id", Read),
        (Get, "/funding", Read),
        (Post, "/capital/refresh", Closed),
        (Post, "/recovery/disposition", Recovery),
        (Post, "/recovery/release", Recovery),
        (Get, "/recovery/pending", Read),
        (Post, "/venue/cash-reanchor", ReanchorCash),
        (Get, "/venue/cutover", Read),
        (Post, "/venue/cutover/certify", Certify),
    ]
};

/// A request a mode refuses: 409 with `{"error": <error>}` before any work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RouteRefusal {
    pub(crate) error: &'static str,
}

impl RouteRefusal {
    pub(crate) const STATUS: StatusCode = StatusCode::CONFLICT;
}

/// The route of `method path`, as the router dispatches it: a route whose
/// pattern has no parameter wins over one that has (`/funding/quote` is
/// never `/funding/:id`), then the method must be one the route has. HEAD,
/// OPTIONS and every other method have no route here.
pub(crate) fn classify(method: &Method, path: &str) -> Option<RouteClass> {
    let verb = if method == Method::GET {
        Verb::Get
    } else if method == Method::POST {
        Verb::Post
    } else if method == Method::DELETE {
        Verb::Delete
    } else {
        return None;
    };
    let fits = |static_only: bool| {
        ROUTES.iter().filter(move |(_, pattern, ..)| {
            !(static_only && pattern.contains(':')) && matches(pattern, path)
        })
    };
    let mut found = fits(true).peekable();
    let found: Vec<_> = if found.peek().is_some() {
        found.collect()
    } else {
        fits(false).collect()
    };
    found
        .iter()
        .find(|(route_verb, ..)| *route_verb == verb)
        .map(|(_, _, class)| *class)
}

/// Segment by segment: a `:name` segment fits one non-empty segment.
fn matches(pattern: &str, path: &str) -> bool {
    let (mut pattern, mut path) = (pattern.split('/'), path.split('/'));
    loop {
        match (pattern.next(), path.next()) {
            (None, None) => return true,
            (Some(expected), Some(segment))
                if expected == segment || (expected.starts_with(':') && !segment.is_empty()) => {},
            _ => return false,
        }
    }
}

impl CutoverMode {
    /// The gate's reason (`ReadOnly(reason)` at the choke point).
    pub(crate) fn gate_reason(&self) -> ReadOnlyReason {
        match self {
            Self::Cutover { .. } => ReadOnlyReason::Cutover,
            Self::PreActivation { .. } => ReadOnlyReason::PreActivation,
            Self::ReadOnly { .. } => ReadOnlyReason::UidMismatch,
        }
    }

    /// The run the mode names: the pending one in cutover mode (if any),
    /// else the complete one.
    pub(crate) fn run(&self) -> Option<Uuid> {
        match *self {
            Self::Cutover { pending } => pending,
            Self::PreActivation { cutover_id } | Self::ReadOnly { cutover_id } => Some(cutover_id),
        }
    }

    /// `robsond_venue_mode{mode}` (§6.10); `read_only` pages.
    pub(crate) fn metric_label(&self) -> &'static str {
        match self {
            Self::Cutover { .. } => "cutover",
            Self::PreActivation { .. } => "ordinary",
            Self::ReadOnly { .. } => "read_only",
        }
    }

    /// Whether the account observed is not the bound one: 8k-3's cash
    /// conclusions and 8l-5's re-anchor must not run (§6.1).
    pub(crate) fn foreign_account(&self) -> bool {
        matches!(self, Self::ReadOnly { .. })
    }

    /// The API's policy for `method path` (the request's path, without its
    /// query). Unknown routes are refused too.
    pub(crate) fn admits(&self, method: &Method, path: &str) -> Result<RouteClass, RouteRefusal> {
        admit_read_only(self.gate_reason(), method, path)
    }
}


/// The mounted API's policy, using the same fence as the mutation choke point.
pub(crate) fn admit_read_only(
    reason: ReadOnlyReason,
    method: &Method,
    path: &str,
) -> Result<RouteClass, RouteRefusal> {
    use RouteClass::*;
    const CUTOVER: &[RouteClass] = &[Read, Certify, Recovery];
    const PRE_ACTIVATION: &[RouteClass] = &[Read, Certify, Recovery, ReanchorCash];
    const READ_ONLY: &[RouteClass] = &[Read];
    let (error, admitted) = match reason {
        ReadOnlyReason::Cutover => ("cutover_mode", CUTOVER),
        ReadOnlyReason::PreActivation => ("pre_activation", PRE_ACTIVATION),
        ReadOnlyReason::UidMismatch => ("read_only", READ_ONLY),
        ReadOnlyReason::NonTrading => ("non_trading", READ_ONLY),
    };
    classify(method, path)
        .filter(|class| admitted.contains(class))
        .ok_or(RouteRefusal { error })
}
