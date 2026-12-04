#![cfg(all(test, feature = "postgres"))]

use super::*;

/// PS-2a's non-trading budget bootstrap (its connection owner is allowed
/// above), the budget it builds, PS-3's TIME owner on it and PS-5b's reads
/// are composed only by the daemon's non-trading start (PS-6). Since 8m-6
/// `main` builds that daemon only through the factory's sealed
/// `VenueFactory::spot_selection`, the one caller of its constructor.
#[test]
fn ps6_only_the_non_trading_start_composes_the_budget_owner_and_reads() {
    let sources = production_sources();
    // PS-3: the TIME owner's non-trading constructor takes the budget and its
    // TIME handle; nothing else does. PS-5b: the read owner holds the same
    // budget. PS-6: the daemon's non-trading start alone builds all three.
    let (clock, reads) = ("venue_clock_owner.rs", "venue_clock_owner/reads.rs");
    let daemon = "daemon.rs";
    for (needle, owners) in [
        ("observe_non_trading", &[][..]),
        ("bootstrap::non_trading(", &[daemon]),
        ("NonTradingBudget", &[clock, reads]),
        (".time_owner()", &[clock]),
        ("ClockOwner::non_trading(", &[daemon]),
        ("SpotReads::new(", &[daemon]),
        ("non_trading_spot(", &[daemon, "venue.rs"]),
    ] {
        let outside: BTreeSet<&str> = sources
            .iter()
            .filter(|s| s.text.contains(needle) && !s.file.starts_with("venue_budget/"))
            .map(|s| s.file.as_str())
            .filter(|file| !owners.contains(file))
            .collect();
        assert!(outside.is_empty(), "{needle} reached from {outside:?}");
    }
    // 8m-6, exact tokens checked apart: the constructor is defined only in
    // the daemon and called once, by the sealed factory in `venue.rs`; the
    // factory is called once, by `main`. No other file calls either.
    let count = |needle: &str| -> Vec<(String, usize)> {
        sources
            .iter()
            .map(|s| (s.file.clone(), s.text.matches(needle).count()))
            .filter(|(_, n)| *n > 0)
            .collect()
    };
    let once = |file: &str| vec![(file.to_string(), 1)];
    assert_eq!(count("pub fn non_trading_spot("), once(daemon));
    assert_eq!(count("Daemon::non_trading_spot("), once("venue.rs"));
    assert_eq!(count("VenueFactory::spot_selection("), once("main.rs"));
    assert_eq!(count("pub fn spot_selection("), once("venue.rs"));
    let sealed = squeeze(&function(&source("venue.rs"), "pub fn spot_selection("));
    assert!(sealed.contains("crate::Daemon::non_trading_spot("), "{sealed}");
    assert_eq!(unclosed_spot_clients(&sealed), Vec::<String>::new(), "{sealed}");
    let owner = source("venue_clock_owner.rs");
    assert_eq!(owner.matches(".time_owner()").count(), 1, "{owner}");
    // PS-6's order, once each, in one function: the budget, the owner on it,
    // the reads on the owner's handle, then the owner's spawn as its result.
    let text = source(daemon);
    for needle in [
        "bootstrap::non_trading(",
        "ClockOwner::non_trading(",
        "SpotReads::new(",
    ] {
        assert_eq!(text.matches(needle).count(), 1, "{needle}");
    }
    let at = |text: &str, needle: &str| {
        text.find(needle).unwrap_or_else(|| panic!("`{needle}` not in {text}"))
    };
    let compose = squeeze(&function(&text, "async fn non_trading_owner("));
    let steps = [
        "bootstrap::non_trading(",
        "ClockOwner::non_trading(",
        "SpotReads::new(owner.handle(),",
    ];
    assert!(steps.windows(2).all(|w| at(&compose, w[0]) < at(&compose, w[1])), "{compose}");
    assert!(compose.ends_with("Ok((owner.spawn(),reads))}"), "{compose}");
    // PLAN §6.9, §6.12.9: the native clock is initialized once, by the
    // constructor, after its refusals and before anything is built, so a host
    // without it refuses before any epoch; the composition only takes it.
    assert!(!compose.contains("NativeClock::initialize"), "{compose}");
    assert_eq!(text.matches("NativeClock::initialize()").count(), 1, "{text}");
    let built = squeeze(&function(&text, "pub fn non_trading_spot("));
    let order = [
        "||!client.is_closed()",
        "NativeClock::initialize()",
        "Self::assemble_with_recovery(",
        "Some((client,Arc::new(clock))),",
    ];
    assert!(order.windows(2).all(|w| at(&built, w[0]) < at(&built, w[1])), "{built}");
    // Its only caller is the non-trading branch of the epoch's start, after
    // the gate's epoch and 8m-6's mode label (§6.9 step 1), and returning
    // before `production_input()`.
    let start = squeeze(&function(&text, "async fn start_epoch(&self,"));
    let branch = at(&start, "ifletSpotStart::NonTrading{client,clock}=&self.spot_start{");
    let labelled = at(&start, "letmode=select_mode(self.order_journal.gate(),pool,");
    let composed = at(&start, "non_trading_owner(pool,tenant_id,&start,client,clock)");
    assert!(at(&start, "begin_epoch(") < branch && branch < labelled, "{start}");
    assert!(labelled < composed && text.matches("select_mode(").count() == 2, "{start}");
    let evidence = at(&start, "match&self.cutover_evidence{");
    let mode = at(&start, "ifmode.gate_reason()==robson_exec::gate::ReadOnlyReason::Cutover");
    let context = at(&start, "self.certificate_context(tenant_id)");
    let service = at(&start, "CutoverCertificate::new(");
    assert!(labelled < evidence && evidence < mode && mode < context);
    assert!(context < composed && composed < service);
    // C-3a §1.1: the pending rows, then the durable suspensions, after the
    // label and before the certificate and the owner.
    c3a_start_order(&start).unwrap();

    // Non-trading starts publish their reads until the stop and serve the
    // API in every mode (8m-6); a certificate service, when built, is only an
    // extension of that router.
    let run = squeeze(&function(&text, "pub async fn run_until("));
    let start = at(&run, "ifletSome(reads)=prepared_start.reads{");
    let trading = at(&run, "journal.acquire(OperationKind::Startup)");
    let non_trading = &run[start..trading];
    let sequence = [
        "self.spot_reads.send_replace(Some(reads));",
        "letcertificate=prepared_start.certificate;",
        "self.start_api_server_until(shutdown.clone(),",
        "Some(certificate)=>router.layer(axum::Extension(certificate)),None=>router,",
        "asked.ask_by(tokio::time::Instant::now(),\"api_unavailable\");",
    ];
    assert!(
        sequence
            .windows(2)
            .all(|pair| { at(non_trading, pair[0]) < at(non_trading, pair[1]) }),
        "{non_trading}"
    );
    assert!(
        non_trading.ends_with("returnOk(());}letmutworkers=Vec::new();letstarted=match"),
        "{non_trading}"
    );
    assert!(!non_trading.contains("self.serve("), "{non_trading}");
    // C-3a §1.2: then the boundary poll, inline, and only then the stop.
    c3a_run_until_poll(non_trading).unwrap();
    c3a_poll_loop(&squeeze(&function(&text, "async fn non_trading_poll("))).unwrap();
    assert_eq!(text.matches("CutoverCertificate::new(").count(), 1, "{text}");
    let raw = fs::read_to_string(src().join(daemon)).unwrap();
    evidence_fixture_is_test_only(&sources, &raw).unwrap();
    usdm_observer_only_in_the_builder(&sources).unwrap();
    assert_eq!(text.matches(".send_replace(Some(").count(), 1, "{text}");
    // Its one connection inherits the pool's bounds and tightens them at
    // startup, before its first statement.
    let observe = squeeze(&function(
        &source("venue_budget/bootstrap.rs"),
        "pub(crate) async fn observe_non_trading(",
    ));
    assert!(
        observe.contains(
            r#"letoptions=(*pool.connect_options()).clone().options([("lock_timeout","300ms"),("statement_timeout","1s"),("idle_in_transaction_session_timeout","1s"),]);"#
        ),
        "{observe}"
    );
    assert!(observe.contains("letmutconnection=options.connect().await"), "{observe}");
}

/// C-3a §1.1, §3.1: in `start_epoch` (squeezed), the label, the pending rows,
/// the durable suspensions, then the certificate's evidence and the owner.
fn c3a_start_order(start: &str) -> Result<(), String> {
    let at = |needle: &str| start.find(needle).ok_or(format!("`{needle}` not in {start}"));
    let order = [
        at("letmode=select_mode(self.order_journal.gate(),pool,")?,
        at("crate::boundary::write_pending(&pool,&accounting,crate::wall::now())")?,
        at(".load_stream_suspensions().await?")?,
        at("match&self.cutover_evidence{")?,
        at("non_trading_owner(pool,tenant_id,&start,client,clock)")?,
    ];
    if order.windows(2).all(|w| w[0] < w[1]) {
        Ok(())
    } else {
        Err(format!("{order:?}: {start}"))
    }
}

/// C-3a §1.2, §3.1: in `run_until`'s non-trading slice (squeezed), after the
/// API: the poll's registration, the poll inline under `unless_stopped`, the
/// stop's result, then the reads withdrawn; nothing spawned, served or
/// started up there.
fn c3a_run_until_poll(non_trading: &str) -> Result<(), String> {
    let mut from = non_trading
        .find("asked.ask_by(tokio::time::Instant::now(),\"api_unavailable\");")
        .ok_or("no API branch")?;
    for needle in [
        ".register()",
        "unless_stopped(self.non_trading_poll(",
        "Ok(())=>stopping.await,",
        "self.spot_reads.send_replace(None);",
    ] {
        from += non_trading[from..].find(needle).ok_or(format!("`{needle}` out of order"))?;
    }
    for refused in ["tokio::spawn(", "self.serve(", "self.start_up("] {
        if non_trading.contains(refused) {
            return Err(format!("{refused} in the non-trading slice: {non_trading}"));
        }
    }
    Ok(())
}

/// C-3a §1.2, §3.1: the poll's loop selects the stop's cancellation first,
/// before either tick, and its guard is dropped once, as its last statement,
/// after the loop. C-7 S2c: its `now` is the daemon's wall, never
/// `Utc::now()`. `poll` is the squeezed `non_trading_poll`.
fn c3a_poll_loop(poll: &str) -> Result<(), String> {
    let at = |needle: &str| poll.find(needle).ok_or(format!("`{needle}` not in {poll}"));
    if !poll.contains("letnow=crate::wall::now();") || poll.contains("Utc::now()") {
        return Err(format!("the poll's now is not the daemon's wall: {poll}"));
    }
    let (biased, cancelled) = (at("biased;")?, at("shutdown.cancelled()=>break")?);
    let (cutover, ordinary) = (at("boundary_tick(")?, at("ordinary_tick(")?);
    let looped = at("loop{")?;
    if !(looped < biased && biased < cancelled && cancelled < cutover && cancelled < ordinary) {
        return Err(format!("the cancellation arm does not come first: {poll}"));
    }
    if poll.matches("drop(retiring)").count() != 1 || !poll.ends_with("drop(retiring);}") {
        return Err(format!("the guard is not dropped once, last: {poll}"));
    }
    Ok(())
}

/// The C-3a amendments keep their negative mutants: the pending rows after
/// the owner; the poll after the stop's result, or spawned; the
/// cancellation arm removed; the guard dropped before the loop.
#[test]
fn ps6_c3a_amendments_refuse_their_mutants() {
    let text = source("daemon.rs");
    let start = squeeze(&function(&text, "async fn start_epoch(&self,"));
    c3a_start_order(&start).unwrap();
    let pending = "crate::boundary::write_pending(&pool,&accounting,crate::wall::now())";
    let owner = "non_trading_owner(pool,tenant_id,&start,client,clock)";
    let late =
        start
            .replacen(pending, "pending()", 1)
            .replacen(owner, &format!("{owner};{pending}"), 1);
    assert!(c3a_start_order(&late).is_err(), "pending rows after the owner survived");

    let run = squeeze(&function(&text, "pub async fn run_until("));
    let begin = run.find("ifletSome(reads)=prepared_start.reads{").unwrap();
    let end = run.find("journal.acquire(OperationKind::Startup)").unwrap();
    let non_trading = &run[begin..end];
    c3a_run_until_poll(non_trading).unwrap();
    let poll = "unless_stopped(self.non_trading_poll(";
    let after = non_trading.replacen(poll, "unless_stopped(self.other(", 1).replacen(
        "Ok(())=>stopping.await,",
        &format!("Ok(())=>stopping.await,{poll}"),
        1,
    );
    assert!(c3a_run_until_poll(&after).is_err(), "the poll after the stop's result survived");
    let spawned = non_trading.replacen(poll, "tokio::spawn(self.non_trading_poll(", 1);
    assert!(c3a_run_until_poll(&spawned).is_err(), "a spawned poll survived");

    let raw = squeeze(&function(&text, "async fn non_trading_poll("));
    c3a_poll_loop(&raw).unwrap();
    let unarmed = raw.replacen("_=shutdown.cancelled()=>break,ticked=", "ticked=", 1);
    assert_ne!(unarmed, raw);
    assert!(c3a_poll_loop(&unarmed).is_err(), "a loop without its cancellation arm survived");
    let early = raw.replacen("drop(retiring);}", "}", 1).replacen(
        "interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);loop{",
        "interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);drop(retiring);loop{",
        1,
    );
    assert_ne!(early, raw);
    assert!(c3a_poll_loop(&early).is_err(), "the guard dropped before the loop survived");
    // C-7 S2c: the poll's `now` back on the system clock.
    let system = raw.replacen("letnow=crate::wall::now();", "letnow=Utc::now();", 1);
    assert_ne!(system, raw);
    assert!(c3a_poll_loop(&system).is_err(), "the poll off the wall survived");
    let started =
        start.replacen(pending, "crate::boundary::write_pending(&pool,&accounting,Utc::now())", 1);
    assert_ne!(started, start);
    assert!(c3a_start_order(&started).is_err(), "the start off the wall survived");
}

/// C-1b §4.1: the fixture evidence setter is a test-only definition in the
/// daemon, once, and no production code calls it (`sources` are production
/// code, `raw` the daemon's whole file).
fn evidence_fixture_is_test_only(sources: &[Source], raw: &str) -> Result<(), String> {
    let gated =
        "#[cfg(all(test, feature = \"postgres\"))]\n    pub(crate) fn with_cutover_evidence(";
    if raw.matches("fn with_cutover_evidence(").count() != 1 || !raw.contains(gated) {
        return Err("with_cutover_evidence( is not one test-only definition".into());
    }
    let called: Vec<&str> = sources
        .iter()
        .filter(|s| s.text.contains("with_cutover_evidence("))
        .map(|s| s.file.as_str())
        .collect();
    if !called.is_empty() {
        return Err(format!("with_cutover_evidence( in production: {called:?}"));
    }
    Ok(())
}

/// C-1b §1.2, §4.1: C6's USD-M client (the recipe's `observer()`) is built
/// only inside the sealed selection's evidence builder closure, which a start
/// calls only in cutover mode; `UsdmReadObserver` is named only by the
/// report, the evidence and that closure. The existing USD-M and Spot client
/// sites are unchanged.
fn usdm_observer_only_in_the_builder(sources: &[Source]) -> Result<(), String> {
    let venue = sources.iter().find(|s| s.file == "venue.rs").ok_or("no venue.rs")?;
    let sealed = squeeze(&function(&venue.text, "pub fn spot_selection("));
    let opening = "letevidence:crate::daemon::CutoverEvidenceBuilder=Arc::new(move|reads,_epoch,\
                   accounting,symbol|{";
    let start = sealed.find(opening).ok_or_else(|| format!("no evidence builder: {sealed}"))?;
    let end = start
        + sealed[start..]
            .find("});crate::Daemon::non_trading_spot(")
            .ok_or_else(|| format!("the builder is not handed to the daemon: {sealed}"))?;
    let closure = &sealed[start..end];
    let built: Vec<(String, usize)> = sources
        .iter()
        .map(|s| (s.file.clone(), squeeze(&s.text).matches(".observer()").count()))
        .filter(|(_, n)| *n > 0)
        .collect();
    if built != [("venue.rs".to_string(), 1)] || closure.matches(".observer()").count() != 1 {
        return Err(format!("the USD-M observer is built outside the builder: {built:?}"));
    }
    if !closure.contains(
        "letobserver:Arc<dyncrate::cutover_evidence::UsdmReadObserver>=recipe.observer();",
    ) || !sealed.ends_with(
        "crate::Daemon::non_trading_spot(config,venue,feed,ohlcv,None,pool,client,Some(evidence),)}",
    ) {
        return Err(format!("not the builder's observer: {sealed}"));
    }
    let named: BTreeSet<&str> = sources
        .iter()
        .filter(|s| s.text.contains("UsdmReadObserver"))
        .map(|s| s.file.as_str())
        .collect();
    let allowed = BTreeSet::from(["cutover_report.rs", "cutover_evidence.rs", "venue.rs"]);
    if named != allowed || squeeze(&venue.text).matches("UsdmReadObserver").count() != 1 {
        return Err(format!("UsdmReadObserver named by {named:?}"));
    }
    Ok(())
}

/// The C-1b amendments keep their negative mutants: a production call of
/// the fixture setter, or the observer built eagerly in the factory body
/// (or a second time), is found.
#[test]
fn ps6_c1b_amendments_refuse_their_mutants() {
    let sources = production_sources();
    let raw = fs::read_to_string(src().join("daemon.rs")).unwrap();
    evidence_fixture_is_test_only(&sources, &raw).unwrap();
    usdm_observer_only_in_the_builder(&sources).unwrap();
    let with = |file: &str, edit: &dyn Fn(&str) -> String| -> Vec<Source> {
        let mut mutated = sources.clone();
        let site = mutated.iter_mut().find(|s| s.file == file).expect(file);
        site.text = edit(&site.text);
        mutated
    };
    let called = with("daemon.rs", &|text| {
        format!("{text}\nfn f(d: D) {{ d.with_cutover_evidence(b); }}\n")
    });
    assert!(
        evidence_fixture_is_test_only(&called, &raw).is_err(),
        "a production call survived"
    );
    let ungated = raw.replace(
        "#[cfg(all(test, feature = \"postgres\"))]\n    pub(crate) fn with_cutover_evidence(",
        "#[cfg(feature = \"postgres\")]\n    pub(crate) fn with_cutover_evidence(",
    );
    assert!(
        evidence_fixture_is_test_only(&sources, &ungated).is_err(),
        "an ungated definition"
    );
    let eager = with("venue.rs", &|text| {
        text.replacen(
            "let recipe = UsdmRecipe::of(&config)?;",
            "let recipe = UsdmRecipe::of(&config)?; let eager = recipe.observer();",
            1,
        )
    });
    assert!(usdm_observer_only_in_the_builder(&eager).is_err(), "an eager observer survived");
    let elsewhere = with("daemon.rs", &|text| format!("{text}\nfn f(r: R) {{ r.observer(); }}\n"));
    assert!(
        usdm_observer_only_in_the_builder(&elsewhere).is_err(),
        "a second observer survived"
    );
    let named = with("daemon.rs", &|text| {
        format!("{text}\nuse crate::cutover_evidence::UsdmReadObserver;\n")
    });
    assert!(
        usdm_observer_only_in_the_builder(&named).is_err(),
        "another observer user survived"
    );
}

/// Every squeezed call `needle…)` in `code`: its arguments, split at their
/// top-level commas (a trailing comma adds none).
fn call_arguments(code: &str, needle: &str) -> Vec<Vec<String>> {
    let code = squeeze(code);
    let mut calls = Vec::new();
    for (at, _) in code.match_indices(needle) {
        let (mut depth, mut args) = (0_usize, vec![String::new()]);
        for c in code[at + needle.len()..].chars() {
            match c {
                ')' | ']' | '}' if depth == 0 => break,
                ',' if depth == 0 => {
                    args.push(String::new());
                    continue;
                },
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth -= 1,
                _ => {},
            }
            args.last_mut().unwrap().push(c);
        }
        if args.last().is_some_and(String::is_empty) {
            args.pop();
        }
        calls.push(args);
    }
    calls
}

/// The client a squeezed argument names: `x`, `Arc::clone(&x)` or `x.clone()`.
fn client_named(arg: &str) -> &str {
    let arg = arg
        .strip_prefix("Arc::clone(&")
        .and_then(|a| a.strip_suffix(')'))
        .unwrap_or(arg);
    arg.strip_suffix(".clone()").unwrap_or(arg)
}

/// The closed-client rule of a non-trading daemon in `code` (PLAN §6.1,
/// §6.3): no legacy Spot adapter or reader, and every non-trading daemon and
/// Spot OHLCV on a client this file closes through the adapter's
/// non-trading constructor. The offending constructions, empty if none.
fn unclosed_spot_clients(code: &str) -> Vec<String> {
    let mut offending: Vec<String> = ["BinanceSpotAdapter::new(", "SpotRestReader::new("]
        .into_iter()
        .filter(|needle| squeeze(code).contains(needle))
        .map(String::from)
        .collect();
    let closed: BTreeSet<String> = call_arguments(code, "BinanceSpotAdapter::non_trading(")
        .iter()
        .filter_map(|args| args.first())
        .map(|arg| client_named(arg).to_string())
        .collect();
    for (needle, client_at) in [("::non_trading_spot(", 6), ("BinanceSpotOhlcv::new(", 0)] {
        for args in call_arguments(code, needle) {
            let client = args.get(client_at).map(|arg| client_named(arg));
            let named = client.is_some_and(|c| !c.is_empty() && c.bytes().all(is_ident));
            if !named || !closed.contains(client.unwrap()) {
                offending.push(format!("{needle}{}", args.join(",")));
            }
        }
    }
    offending
}

/// PS-6's guards (PLAN §8 PS-6): the closed-client rule over every production
/// file (vacuous until 8m-6 builds the first Spot daemon, PLAN §6.3); every
/// prepared Spot send only in the budgeted TIME and read owners; the trading
/// bootstrap's refusal unchanged and never on the non-trading path; the
/// trading budget's row constructor unreachable from production; and the
/// stop's TIME owner joining the reads' slots and blocking permits.
#[test]
fn ps6_a_non_trading_daemon_is_closed_owned_and_never_trading() {
    let sources = production_sources();
    let naming = |needle: &str| -> BTreeSet<String> {
        sources
            .iter()
            .filter(|s| s.text.contains(needle))
            .map(|s| s.file.clone())
            .collect()
    };
    // The rule finds what it looks for, and accepts the one shape 8m-6 builds.
    let accepted = "let venue = Arc::new(BinanceSpotAdapter::non_trading(Arc::clone(&client))?);\n\
         let ohlcv = BinanceSpotOhlcv::new(client.clone())?;\n\
         Daemon::non_trading_spot(config, venue, feed, ohlcv, None, pool, client,)";
    assert_eq!(unclosed_spot_clients(accepted), Vec::<String>::new());
    // 8m-6's real shape, in the factory's sealed constructor.
    let built = "let venue = Arc::new(BinanceSpotAdapter::non_trading(Arc::clone(&client))?);\n\
         let ohlcv = Arc::new(BinanceSpotOhlcv::new(Arc::clone(&client))?);\n\
         crate::Daemon::non_trading_spot(config, venue, feed, ohlcv, None, pool, client)";
    assert_eq!(unclosed_spot_clients(built), Vec::<String>::new());
    for refused in [
        "BinanceSpotAdapter::new(client)",
        "SpotRestReader::new(Arc::clone(&client))",
        "BinanceSpotAdapter::non_trading(Arc::clone(&closed));\n\
         Daemon::non_trading_spot(c, v, f, o, None, p, other)",
        "BinanceSpotAdapter::non_trading(closed); BinanceSpotOhlcv::new(Arc::new(open))",
        "BinanceSpotAdapter::non_trading(closed); Daemon::non_trading_spot(c, v, f, o, None, p)",
        // The different-client mutants of the factory's shape.
        "BinanceSpotAdapter::non_trading(Arc::clone(&client));\n\
         crate::Daemon::non_trading_spot(config, venue, feed, ohlcv, None, pool, other)",
        "BinanceSpotAdapter::non_trading(Arc::clone(&client));\n\
         BinanceSpotOhlcv::new(Arc::clone(&other))",
    ] {
        assert!(!unclosed_spot_clients(refused).is_empty(), "{refused}");
    }
    for source in &sources {
        let offending = unclosed_spot_clients(&source.text);
        assert!(offending.is_empty(), "{}: {offending:?}", source.file);
    }
    // Only the budgeted owners prepare a Spot send.
    let owners: BTreeSet<String> = [
        "venue_clock_owner.rs",
        "venue_clock_owner/commission.rs",
        "venue_clock_owner/reads.rs",
    ]
    .map(String::from)
    .into();
    for needle in [
        "prepare_spot_time(",
        "prepare_spot_commission(",
        "prepare_spot_read(",
    ] {
        let named = naming(needle);
        assert!(named.is_subset(&owners), "{needle} reached from {named:?}");
    }
    let only = |file: &str| BTreeSet::from([file.to_string()]);
    assert_eq!(naming("prepare_spot_read("), only("venue_clock_owner/reads.rs"));
    // `production_input()` is 8o's and still refuses; the non-trading branch
    // returns before it (`the_non_trading_start_never_calls_production_input`).
    let bootstrap = squeeze(&source("venue_budget/bootstrap.rs"));
    assert!(
        bootstrap.contains(
            "pub(crate)fnproduction_input()->Result<BootstrapInput,BudgetError>{Err(BudgetError::\
             PrerequisiteRefusal)}"
        ),
        "{bootstrap}"
    );
    let callers: BTreeSet<String> =
        ["daemon.rs", "venue_budget/bootstrap.rs"].map(String::from).into();
    assert_eq!(naming("production_input("), callers);
    let start = squeeze(&function(&source("daemon.rs"), "async fn start_epoch(&self,"));
    let branch = start.find("ifletSpotStart::NonTrading{").expect("the non-trading branch");
    let returned = branch + start[branch..].find("returnOk(PreparedStart{").expect("its return");
    let refusal = start.find("production_input()").expect("the trading refusal");
    assert!(returned < refusal && !start[branch..returned].contains("production_input"));
    // The trading budget's rows constructor has no production caller.
    assert_eq!(naming("from_rows("), only("venue_budget/state.rs"));
    assert_eq!(source("venue_budget/state.rs").matches("from_rows(").count(), 1);
    // The stop owns one clock closing, which joins the reads: the reads take
    // the owner's slots and permits, and the join takes them all back.
    let reads = source("venue_clock_owner/reads.rs");
    assert!(!reads.contains("Semaphore::new("), "{reads}");
    let new = squeeze(&function(&reads, "pub(crate) fn new("));
    assert!(new.contains("letworkers=Arc::clone(&handle.read_workers);"), "{new}");
    assert!(new.contains("letslots=Arc::clone(&handle.reads_in_flight);"), "{new}");
    let join = squeeze(&function(
        &source("venue_clock_owner/lifecycle.rs"),
        "pub(crate) async fn join(",
    ));
    assert!(
        join.contains(
            "(&self.reads_in_flight,super::READS_IN_FLIGHT),(&self.read_workers,super::\
             READ_WORKERS),]{ifletOk(held)=permits.acquire_many(count).await{held.forget();\
             permits.close();}}"
        ),
        "{join}"
    );
}
