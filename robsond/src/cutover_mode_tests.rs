//! 8m-6 mode proofs (8m PLAN-r4 §6.1, §6.9 steps 1 and 5, §8 row 8m-6):
//! the mode matrix (no row, pending, complete with its account, complete on
//! another account) and its gate reasons; every route of the router in each
//! mode; the route table checked against `api::create_router`'s source; a
//! bad binding fails closed; a position account reads nothing. The PG16
//! tests run the real read over migrations 1 to 56.
use std::collections::BTreeSet;

use anyhow::{ensure, Result};
use robson_exec::venue::VenueId;

use super::*;

const VENUE: &str = VenueId::BINANCE_SPOT;
const UID: &str = "4242";
const SCOPE: &str = "operated";

fn fact(kind: FactKind, cutover_id: Uuid, tenant_id: Uuid, scope: &str, uid: &str) -> Fact {
    Fact {
        kind,
        cutover_id,
        tenant_id,
        account_scope: scope.to_string(),
        uid: uid.to_string(),
    }
}

/// A run's facts as the read returns them: its row and, for a complete
/// run, its account at the scope.
fn certified(tenant: Uuid, run: Uuid) -> Vec<Fact> {
    vec![
        fact(FactKind::Complete, run, tenant, SCOPE, UID),
        fact(FactKind::Account, run, tenant, SCOPE, UID),
    ]
}

#[test]
fn no_row_or_a_pending_run_is_cutover_mode() {
    let (tenant, epoch, run) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    let none = bind(tenant, SCOPE, epoch, &[]).unwrap();
    assert_eq!(none, ModeRead::Cutover { pending: None });
    assert_eq!(none.gate_reason(), ReadOnlyReason::Cutover);
    let pending =
        bind(tenant, SCOPE, epoch, &[fact(FactKind::Pending, run, tenant, SCOPE, UID)]).unwrap();
    assert_eq!(pending.gate_reason(), ReadOnlyReason::Cutover);
    // Cutover mode needs no observation and ignores one, whatever its UID.
    let mode = pending.qualify(FreshUid::new(Uuid::now_v7(), "other")).unwrap();
    assert_eq!(mode, CutoverMode::Cutover { pending: Some(run) });
    assert_eq!(mode.run(), Some(run));
    assert_eq!(
        (mode.gate_reason(), mode.metric_label(), mode.foreign_account()),
        (ReadOnlyReason::Cutover, "cutover", false)
    );
}

#[test]
fn a_fresh_uid_qualifies_a_certified_venue() {
    let (tenant, epoch, run) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    let read = || bind(tenant, SCOPE, epoch, &certified(tenant, run)).unwrap();
    // Refused as pre-activation from the mode read on, before any request.
    assert_eq!(read().gate_reason(), ReadOnlyReason::PreActivation);

    let ordinary = read().qualify(FreshUid::new(epoch, UID)).unwrap();
    assert_eq!(ordinary, CutoverMode::PreActivation { cutover_id: run });
    assert_eq!(
        (ordinary.gate_reason(), ordinary.metric_label(), ordinary.foreign_account()),
        (ReadOnlyReason::PreActivation, "ordinary", false)
    );

    let foreign = read().qualify(FreshUid::new(epoch, "9999")).unwrap();
    assert_eq!(foreign, CutoverMode::ReadOnly { cutover_id: run });
    assert_eq!(foreign.run(), Some(run));
    assert_eq!(
        (foreign.gate_reason(), foreign.metric_label(), foreign.foreign_account()),
        (ReadOnlyReason::UidMismatch, "read_only", true)
    );

    // No observation, one of another epoch, or one without a UID: refused.
    assert_eq!(read().qualify(None), Err(QualifyError::Unobserved));
    assert_eq!(
        read().qualify(FreshUid::new(Uuid::now_v7(), UID)),
        Err(QualifyError::StaleObservation)
    );
    assert_eq!(FreshUid::new(epoch, ""), None);
}

#[test]
fn a_bad_binding_fails_closed() {
    let (tenant, epoch) = (Uuid::now_v7(), Uuid::now_v7());
    let (run, other_run, other_tenant) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    let complete = fact(FactKind::Complete, run, tenant, SCOPE, UID);
    let account = |cutover_id, tenant_id, scope: &str, uid: &str| {
        fact(FactKind::Account, cutover_id, tenant_id, scope, uid)
    };
    let cases: Vec<(Vec<Fact>, BindingError)> = vec![
        (vec![complete.clone()], BindingError::CompleteWithoutAccount),
        (vec![account(run, tenant, SCOPE, UID)], BindingError::AccountWithoutCertificate),
        (
            vec![
                fact(FactKind::Pending, run, tenant, SCOPE, UID),
                account(run, tenant, SCOPE, UID),
            ],
            BindingError::AccountWithoutCertificate,
        ),
        // The scope bound to another tenant.
        (
            vec![account(other_run, other_tenant, SCOPE, UID)],
            BindingError::AccountWithoutCertificate,
        ),
        (
            vec![complete.clone(), account(other_run, tenant, SCOPE, UID)],
            BindingError::AccountMismatch,
        ),
        (
            vec![complete.clone(), account(run, tenant, SCOPE, "9999")],
            BindingError::AccountMismatch,
        ),
        (
            vec![complete.clone(), account(run, other_tenant, SCOPE, UID)],
            BindingError::AccountMismatch,
        ),
        // The tenant also bound at another scope of the venue.
        (
            vec![
                complete.clone(),
                account(run, tenant, SCOPE, UID),
                account(other_run, tenant, "other", UID),
            ],
            BindingError::AccountMismatch,
        ),
        (
            vec![
                fact(FactKind::Complete, run, tenant, "other", UID),
                account(run, tenant, "other", UID),
            ],
            BindingError::ScopeMismatch,
        ),
        (
            vec![
                complete.clone(),
                fact(FactKind::Pending, other_run, tenant, SCOPE, UID),
            ],
            BindingError::PendingBesideComplete,
        ),
        (
            vec![
                fact(FactKind::Pending, run, tenant, SCOPE, UID),
                fact(FactKind::Pending, other_run, tenant, SCOPE, UID),
            ],
            BindingError::DuplicateRun,
        ),
        (
            vec![
                complete.clone(),
                fact(FactKind::Complete, other_run, tenant, SCOPE, UID),
            ],
            BindingError::DuplicateRun,
        ),
        (
            vec![fact(FactKind::Pending, run, other_tenant, SCOPE, UID)],
            BindingError::Malformed,
        ),
        (
            vec![
                fact(FactKind::Complete, run, tenant, SCOPE, ""),
                account(run, tenant, SCOPE, ""),
            ],
            BindingError::Malformed,
        ),
        (
            vec![fact(FactKind::Pending, run, tenant, SCOPE, UID); LIMIT],
            BindingError::TooManyRows,
        ),
    ];
    for (facts, expected) in cases {
        assert_eq!(bind(tenant, SCOPE, epoch, &facts), Err(expected), "{facts:?}");
    }
}

#[tokio::test]
async fn a_position_account_reads_nothing() {
    assert!(applies(AccountKind::BalanceAccount));
    assert!(!applies(AccountKind::PositionAccount));
    // A lazy pool on a socket that does not exist: any statement would fail
    // the read.
    let options = sqlx::postgres::PgConnectOptions::new_without_pgpass()
        .socket("/nonexistent/robsond-cutover-mode");
    let pool = PgPool::connect_lazy_with(options);
    let read = read(
        &pool,
        AccountKind::PositionAccount,
        Uuid::now_v7(),
        VENUE,
        SCOPE,
        Uuid::now_v7(),
    )
    .await;
    assert!(matches!(read, Ok(None)), "{read:?}");
}

/// A concrete path of a route pattern.
fn concrete(pattern: &str) -> String {
    pattern
        .split('/')
        .map(|segment| {
            if segment.starts_with(':') {
                "0190a1b2-c3d4"
            } else {
                segment
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn method(verb: Verb) -> Method {
    match verb {
        Verb::Get => Method::GET,
        Verb::Post => Method::POST,
        Verb::Delete => Method::DELETE,
    }
}

/// Every route in every mode: GETs everywhere; the certify and recovery
/// POSTs in cutover and pre-activation; the cash re-anchor in pre-activation
/// only; nothing else, each refusal with its mode's error.
#[test]
fn the_route_matrix_admits_only_the_mode_s_allowlist() {
    let run = Uuid::now_v7();
    let modes = [
        (CutoverMode::Cutover { pending: None }, "cutover_mode"),
        (CutoverMode::PreActivation { cutover_id: run }, "pre_activation"),
        (CutoverMode::ReadOnly { cutover_id: run }, "read_only"),
    ];
    for (verb, pattern, class, _) in ROUTES {
        let (method, path) = (method(verb), concrete(pattern));
        assert_eq!(classify(&method, &path), Some(class), "{method} {path}");
        for (mode, error) in modes {
            let admitted = match (class, mode) {
                (RouteClass::Read, _) => true,
                (RouteClass::Certify | RouteClass::Recovery, CutoverMode::ReadOnly { .. }) => false,
                (RouteClass::Certify | RouteClass::Recovery, _) => true,
                (RouteClass::CashReanchor, CutoverMode::PreActivation { .. }) => true,
                (RouteClass::CashReanchor | RouteClass::Closed, _) => false,
            };
            let expected = if admitted {
                Ok(class)
            } else {
                Err(RouteRefusal { error })
            };
            assert_eq!(mode.admits(&method, &path), expected, "{mode:?} {method} {path}");
        }
    }
    assert_eq!(RouteRefusal::STATUS, StatusCode::CONFLICT);
    // The exact admitted non-GET routes per mode.
    let admitted = |mode: CutoverMode| {
        ROUTES
            .iter()
            .filter(|(verb, ..)| *verb != Verb::Get)
            .filter(|(verb, pattern, ..)| mode.admits(&method(*verb), &concrete(pattern)).is_ok())
            .map(|(_, pattern, ..)| *pattern)
            .collect::<Vec<_>>()
    };
    let cutover = [
        "/recovery/disposition",
        "/recovery/release",
        "/venue/cutover/certify",
    ];
    assert_eq!(admitted(modes[0].0), cutover);
    assert_eq!(admitted(modes[1].0), [
        "/recovery/disposition",
        "/recovery/release",
        "/venue/cash-reanchor",
        "/venue/cutover/certify"
    ]);
    assert!(admitted(modes[2].0).is_empty());
}

/// Exact matching: no prefix, no trailing slash, no extra segment, no
/// method a route lacks, a static route over a parameter, and no HEAD,
/// OPTIONS or PUT. Each is refused in every mode.
#[test]
fn unknown_requests_are_refused_in_every_mode() {
    let unknown = [
        (Method::GET, "/nope"),
        (Method::GET, "/positions/"),
        (Method::GET, "/positions/1/2"),
        (Method::GET, "/recovery"),
        (Method::GET, "/venue/cutover/"),
        (Method::GET, "/funding/quote"),
        (Method::POST, "/recovery/release/x"),
        (Method::POST, "/recovery/pending"),
        (Method::POST, "/venue/cutover"),
        (Method::POST, "/venue/cutover/certify/"),
        (Method::POST, "/venue/cash-reanchor/"),
        (Method::POST, "/positions//signal"),
        (Method::DELETE, "/positions"),
        (Method::DELETE, "/recovery/release"),
        (Method::PUT, "/recovery/release"),
        (Method::PATCH, "/venue/cutover/certify"),
        (Method::HEAD, "/healthz"),
        (Method::OPTIONS, "/venue/cutover/certify"),
    ];
    let run = Uuid::now_v7();
    for (method, path) in unknown {
        assert_eq!(classify(&method, path), None, "{method} {path}");
        for mode in [
            CutoverMode::Cutover { pending: Some(run) },
            CutoverMode::PreActivation { cutover_id: run },
            CutoverMode::ReadOnly { cutover_id: run },
        ] {
            assert!(mode.admits(&method, path).is_err(), "{mode:?} {method} {path}");
        }
    }
    // A parameter route still fits any one segment.
    assert_eq!(classify(&Method::GET, "/funding/0190"), Some(RouteClass::Read));
    assert_eq!(classify(&Method::POST, "/positions/7/signal"), Some(RouteClass::Closed));
}

/// The index after the `)` closing a `(` just before `text`.
fn closing(text: &str) -> usize {
    let mut depth = 1;
    for (at, character) in text.char_indices() {
        match character {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {},
        }
        if depth == 0 {
            return at;
        }
    }
    panic!("unbalanced: {text}");
}

/// Every `.route(path, verb(handler))` of `api::create_router`, read from its
/// source; a chained method router or another verb panics.
fn router_routes() -> Vec<(Verb, String)> {
    let source = include_str!("api.rs");
    let start = source.find("pub fn create_router<").expect("create_router");
    let body = &source[start..];
    let body = &body[..body.find("\n}\n").expect("create_router's end")];
    let mut routes = Vec::new();
    let mut rest = body;
    while let Some(at) = rest.find(".route(") {
        rest = &rest[at + ".route(".len()..];
        let args = &rest[..closing(rest)];
        let after_quote = args.trim_start().strip_prefix('"').expect("a literal path");
        let path = &after_quote[..after_quote.find('"').unwrap()];
        let expression =
            after_quote[path.len() + 1..].trim_start().strip_prefix(',').unwrap().trim();
        let open = expression.find('(').expect("a method router");
        let verb = match &expression[..open] {
            "get" => Verb::Get,
            "post" => Verb::Post,
            "delete" => Verb::Delete,
            other => panic!("{path}: unexpected method router {other}"),
        };
        let call_end = open + 1 + closing(&expression[open + 1..]);
        let tail = expression[call_end + 1..].trim().trim_end_matches(',').trim();
        assert!(tail.is_empty(), "{path}: chained method router {tail}");
        routes.push((verb, path.to_string()));
    }
    routes
}

/// The table is the router's routes plus exactly the two cutover routes
/// 8m-6's API adds; a route added to the router without a class fails here.
#[test]
fn the_route_table_is_the_router_s() {
    let router = router_routes();
    let router_set: BTreeSet<_> =
        router.iter().cloned().map(|(verb, path)| (format!("{verb:?}"), path)).collect();
    assert_eq!(router_set.len(), router.len(), "a route mounted twice");
    let table = |planned: bool| {
        ROUTES
            .iter()
            .filter(move |route| route.3 == planned)
            .map(|(verb, path, ..)| (format!("{verb:?}"), path.to_string()))
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(table(false), router_set);
    assert_eq!(
        table(true),
        BTreeSet::from([
            ("Get".to_string(), "/venue/cutover".to_string()),
            ("Post".to_string(), "/venue/cutover/certify".to_string()),
        ])
    );
    assert!(table(true).is_disjoint(&router_set), "a cutover route is mounted: unmark it");
    assert_eq!(ROUTES.len(), router.len() + 2);
}

// PostgreSQL: the real read over migrations 1 to 56.

/// One tenant on the Spot venue with its accounting row.
async fn tenant(pool: &PgPool) -> Result<Uuid> {
    let tenant = Uuid::now_v7();
    sqlx::query("INSERT INTO accounting_state (tenant_id,venue_id,budget_model) VALUES ($1,$2,'net_from_start_non_expanding_v1')")
        .bind(tenant).bind(VENUE).execute(pool).await?;
    Ok(tenant)
}

/// A pending run of `tenant` at `scope` for `uid`.
async fn run(pool: &PgPool, tenant: Uuid, scope: &str, uid: &str) -> Result<Uuid> {
    let run = Uuid::now_v7();
    sqlx::query("INSERT INTO venue_cutovers (cutover_id,tenant_id,venue_id,account_scope,state,month,uid,report,report_hash,generation,generation_hash,v1,budget_model,previous_basis,quote_total,basis,command_id,epoch_id,created_at) VALUES ($1,$2,$3,$4,'pending',DATE '2026-12-01',$5,'{}',repeat('0',64),'{\"schema_version\": 1}',repeat('0',64),0,'net_from_start_non_expanding_v1',0,0,0,gen_random_uuid(),gen_random_uuid(),TIMESTAMPTZ '2026-12-10T11:00:00Z')")
        .bind(run).bind(tenant).bind(VENUE).bind(scope).bind(uid).execute(pool).await?;
    Ok(run)
}

async fn end(pool: &PgPool, run: Uuid, state: &str) -> Result<()> {
    let set = match state {
        "complete" => "state = 'complete', completed_at = now(), observations = '{}'",
        _ => "state = 'abandoned', abandoned_at = now(), abandon_reason = 'operator'",
    };
    sqlx::query(&format!("UPDATE venue_cutovers SET {set} WHERE cutover_id = $1"))
        .bind(run)
        .execute(pool)
        .await?;
    Ok(())
}

async fn account(pool: &PgPool, tenant: Uuid, scope: &str, uid: &str, run: Uuid) -> Result<()> {
    sqlx::query("INSERT INTO venue_accounts (venue_id,account_scope,tenant_id,uid,bound_at,cutover_id) VALUES ($1,$2,$3,$4,now(),$5)")
        .bind(VENUE).bind(scope).bind(tenant).bind(uid).bind(run).execute(pool).await?;
    Ok(())
}

async fn mode_of(pool: &PgPool, tenant: Uuid, epoch: Uuid) -> Result<ModeRead, ModeReadError> {
    let read = read(pool, AccountKind::BalanceAccount, tenant, VENUE, SCOPE, epoch).await?;
    Ok(read.expect("a balance account has a mode"))
}

/// No row, a pending run, an abandoned one, and a complete run with its
/// account, qualified by a matching and a foreign UID; another tenant's
/// certificate never decides this tenant's mode.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_mode_read_follows_the_tenant_s_runs(pool: PgPool) -> Result<()> {
    let (tenant, epoch) = (tenant(&pool).await?, Uuid::now_v7());
    let neighbour = self::tenant(&pool).await?;
    let foreign = run(&pool, neighbour, "neighbour", "7777").await?;
    end(&pool, foreign, "complete").await?;
    account(&pool, neighbour, "neighbour", "7777", foreign).await?;
    ensure!(mode_of(&pool, tenant, epoch).await? == ModeRead::Cutover { pending: None });

    let abandoned = run(&pool, tenant, SCOPE, UID).await?;
    end(&pool, abandoned, "abandoned").await?;
    ensure!(mode_of(&pool, tenant, epoch).await? == ModeRead::Cutover { pending: None });

    let certificate = run(&pool, tenant, SCOPE, UID).await?;
    ensure!(
        mode_of(&pool, tenant, epoch).await? == ModeRead::Cutover { pending: Some(certificate) }
    );

    end(&pool, certificate, "complete").await?;
    account(&pool, tenant, SCOPE, UID, certificate).await?;
    let read = mode_of(&pool, tenant, epoch).await?;
    ensure!(read.gate_reason() == ReadOnlyReason::PreActivation);
    ensure!(
        read.qualify(FreshUid::new(epoch, UID))
            == Ok(CutoverMode::PreActivation { cutover_id: certificate })
    );
    ensure!(
        mode_of(&pool, tenant, epoch).await?.qualify(FreshUid::new(epoch, "9999"))
            == Ok(CutoverMode::ReadOnly { cutover_id: certificate })
    );
    Ok(())
}

/// A complete run without its account, an account at a pending run, the
/// tenant's account bound to an abandoned run, and a run at another scope:
/// each binds no mode.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn a_bad_binding_in_the_database_binds_no_mode(pool: PgPool) -> Result<()> {
    let epoch = Uuid::now_v7();
    let binding = |result: Result<ModeRead, ModeReadError>| match result {
        Err(ModeReadError::Binding(error)) => Some(error),
        _ => None,
    };

    let t = tenant(&pool).await?;
    let complete = run(&pool, t, SCOPE, UID).await?;
    end(&pool, complete, "complete").await?;
    ensure!(binding(mode_of(&pool, t, epoch).await) == Some(BindingError::CompleteWithoutAccount));

    let t = tenant(&pool).await?;
    let pending = run(&pool, t, SCOPE, UID).await?;
    account(&pool, t, "pending", UID, pending).await?;
    ensure!(
        binding(mode_of(&pool, t, epoch).await) == Some(BindingError::AccountWithoutCertificate)
    );

    let t = tenant(&pool).await?;
    let abandoned = run(&pool, t, "abandoned", UID).await?;
    end(&pool, abandoned, "abandoned").await?;
    let complete = run(&pool, t, SCOPE, UID).await?;
    end(&pool, complete, "complete").await?;
    account(&pool, t, "abandoned", UID, abandoned).await?;
    ensure!(binding(mode_of(&pool, t, epoch).await) == Some(BindingError::AccountMismatch));

    let t = tenant(&pool).await?;
    let complete = run(&pool, t, "elsewhere", UID).await?;
    end(&pool, complete, "complete").await?;
    account(&pool, t, "elsewhere", UID, complete).await?;
    ensure!(binding(mode_of(&pool, t, epoch).await) == Some(BindingError::ScopeMismatch));
    Ok(())
}

/// The scope's account with another UID than its run's: the binding is
/// refused. Its own database, since an account binds a venue and scope once.
#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn an_account_with_another_uid_binds_no_mode(pool: PgPool) -> Result<()> {
    let t = tenant(&pool).await?;
    let complete = run(&pool, t, SCOPE, UID).await?;
    end(&pool, complete, "complete").await?;
    account(&pool, t, SCOPE, "9999", complete).await?;
    let read = mode_of(&pool, t, Uuid::now_v7()).await;
    ensure!(
        matches!(read, Err(ModeReadError::Binding(BindingError::AccountMismatch))),
        "{read:?}"
    );
    Ok(())
}
