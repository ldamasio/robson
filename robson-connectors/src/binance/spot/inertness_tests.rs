//! ADR-0056 steps 8a, 8b, 8c-2a, 8c-2b, 8c-3a and 8c-3b merge inert (SD12,
//! design note v16 §12.2).
//!
//! Lexical regression checks over the workspace's Rust sources as they are on
//! disk, backed by a review of each part's diff and call paths (a name split
//! across lines, generated code or a file these filters skip can escape them):
//! - outside `binance/spot/`, the exact controlled clock allowance is the only
//!   production reference. No production path, factory included, can construct
//!   the reader, feed, klines, rules cache or venue;
//! - readers, rules projection and cache implement no port. The exact named
//!   input boundaries may import 8g1a's pure scalar parser; the cache may not.
//!   8b's feed and klines additionally import exactly the existing items of the
//!   port each implements (`TradeFeedPort`, `OhlcvPort`). 8c-2b's venue,
//!   `exchange.rs`, and 8c-3a's order path, `trading.rs`, import exactly the
//!   contracts they implement or fill and the types those carry, by path;
//! - an order leaves only through `trading.rs`: one `post_signed_answer` call,
//!   inside `SubmitAttemptLedger::submit` on a one-attempt ledger, so it takes
//!   the journal's grant (8c-1) and the client's gate. A cancel leaves only
//!   through `trading.rs` too: one `delete_signed_answer` call, outside the
//!   ledger and in a function that takes none, as a cancel takes no grant.
//!   These are lexical regression checks, not a proof: an eager block inside
//!   `submit`'s arguments would pass them; review establishes the lazy path. No
//!   spot file calls the non-answer forms (`.post(`, `post_signed(`,
//!   `delete_signed(`), names the gate, or holds an HTTP client;
//! - the reader (`rest.rs`) and klines (`ohlcv.rs`, public only) use the
//!   client's encoded, single-shot spot read helpers. The clock has the
//!   unsigned TIME request described below. No spot file names a legacy GET
//!   helper (8c-3, round 2);
//! - they read no configuration and name no testnet host.
//!
//! PS-4 (production non-trading Spot start) adds the closed set of budgeted
//! reads (`reads.rs`, checked as every other spot file) and its one-shot
//! transport (`read_send.rs`, pinned byte for byte as the commission
//! transport is). Outside this module only the transport's signer, defined
//! in `binance_rest.rs`, may name it; PS-5 names its owner here.
//!
//! `robsond`'s venue tests check the other half: the generic factory refuses
//! `binance_spot`, builds no spot venue, and builds no feed on the spot stream
//! base. 8m-6's sealed `VenueFactory::spot_selection` is the one production
//! construction of a Spot venue, a non-trading one, and names the module's
//! items in exactly its allowed lines here. The bounded clock owner and
//! receiver have a separate, exact allowance for one unsigned TIME request.

use std::{
    fs,
    path::{Path, PathBuf},
};

fn crate_dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn spot_dir() -> PathBuf {
    crate_dir().join("src/binance/spot")
}

/// Every `.rs` file under `dir`, build output and hidden directories aside.
fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            if name != "target" && name != "node_modules" && !name.starts_with('.') {
                rust_files(&path, out);
            }
        } else if name.ends_with(".rs") {
            out.push(path);
        }
    }
}

/// The spot module's sources other than its tests.
fn spot_production_sources() -> Vec<(PathBuf, String)> {
    let mut files = Vec::new();
    rust_files(&spot_dir(), &mut files);
    files
        .into_iter()
        .filter(|path| !path.to_string_lossy().ends_with("_tests.rs"))
        .map(|path| {
            let text = fs::read_to_string(&path).unwrap();
            (path, text)
        })
        .collect()
}

fn is_ident(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Whether `text` holds `word` with no identifier character on either side.
fn has_word(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + word.len()..].chars().next();
        !before.is_some_and(is_ident) && !after.is_some_and(is_ident)
    })
}

/// Whether `text` reaches the spot module by path: `binance::spot`, a
/// `spot::` path, or `spot` inside a `binance::{...}` group.
fn reaches_spot(text: &str) -> bool {
    let path = text
        .match_indices("spot::")
        .any(|(at, _)| !text[..at].chars().next_back().is_some_and(is_ident));
    let group = text.match_indices("binance::{").any(|(at, found)| {
        let rest = &text[at + found.len()..];
        has_word(&rest[..rest.find('}').unwrap_or(rest.len())], "spot")
    });
    has_word(text, "binance::spot") || path || group
}

/// Item names the spot module defines at top level, whatever their
/// visibility: types, constants and functions.
fn spot_item_names() -> Vec<String> {
    let mut names = Vec::new();
    for (_, text) in spot_production_sources() {
        for line in text.lines() {
            let Some(item) = ["pub(super) ", "pub(crate) ", "pub "]
                .iter()
                .find_map(|visibility| line.strip_prefix(visibility))
            else {
                continue;
            };
            for keyword in ["struct ", "enum ", "trait ", "type ", "const ", "fn "] {
                if let Some(rest) = item.strip_prefix(keyword) {
                    let name: String = rest.chars().take_while(|&c| is_ident(c)).collect();
                    names.push(name);
                }
            }
        }
    }
    names.sort();
    names.dedup();
    names
}

/// Names a reader, record or adapter of this module exposes: never used
/// outside it.
fn spot_type_names() -> Vec<String> {
    spot_item_names()
        .into_iter()
        .filter(|name| {
            ["Spot", "BinanceSpot", "SPOT_", "MY_TRADES_"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
        })
        .collect()
}

/// Whether `text` names a spot endpoint: the spot stream host (not the
/// futures `fstream` one) or the spot klines path.
fn names_spot_endpoint(text: &str) -> bool {
    has_word(text, "stream.binance.com") || text.contains("/api/v3/klines")
}

/// `text` without its comments: prose may name the contracts.
fn code_only(text: &str) -> String {
    text.lines()
        .map(|line| line.split("//").next().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The `robson_exec` items each adapter takes, by path: 8b's feed and klines
/// the existing port each implements, with that port's own types; 8c's venue
/// exactly the venue contracts it implements and the types they carry. No
/// other spot file takes any.
const PORT_ITEMS: [(&str, &[&str]); 4] = [
    ("market_data.rs", &["TradeFeedMessage", "TradeFeedPort", "TradeStream"]),
    ("ohlcv.rs", &["CandleInterval", "ExecError", "OhlcvPort"]),
    ("exchange.rs", &[
        "ExecError",
        "OrderResult",
        "gate::OperationGate",
        "order_journal::OrderJournal",
        "ports::OpenOrderRecord",
        "ports::TradeFill",
        "ports::UserTradeRecord",
        "quantize",
        "venue::AccountKind",
        "venue::AccountOpenOrder",
        "venue::AccountPort",
        "venue::CancelAnswer",
        "venue::Cash",
        "venue::EntryOrReduce",
        "venue::ExecutionCostEnvelope",
        "venue::FundingPort",
        "venue::GovernedInventory",
        "venue::Holding",
        "venue::InventoryObservation",
        "venue::InventoryPort",
        "venue::Mark",
        "venue::MarketKind",
        "venue::OrderLookup",
        "venue::OrderObservation",
        "venue::OrderPhase",
        "venue::OrderRef",
        "venue::PlacedStop",
        "venue::PositionAccountPort",
        "venue::ProtectionKind",
        "venue::ReplaceOutcome",
        "venue::ReplacementProtocol",
        "venue::SettlementPort",
        "venue::SettlementRecord",
        "venue::StopCancelOutcome",
        "venue::StopParams",
        "venue::StopRef",
        "venue::SubmitAttemptLedger",
        "venue::TradePage",
        "venue::TradingPort",
        "venue::Venue",
        "venue::VenueCapabilities",
        "venue::VenueFinalityRule",
        "venue::VenueId",
        "venue::VenueOrderRecord",
        "venue::replace_cancel_then_place",
    ]),
    ("trading.rs", &[
        "ExecError",
        "OrderResult",
        "ports::FeeEvidence",
        "ports::FeeGap",
        "ports::OrderEvidence",
        "ports::TradeFill",
        "venue::CancelAnswer",
        "venue::OrderPhase",
        "venue::PlacedStop",
        "venue::ProtectionKind",
        "venue::StopRef",
        "venue::SubmitAttemptLedger",
        "venue::VenueOrderRecord",
    ]),
];

/// The paths a `use` group names, nested groups flattened: `{A, b::{C, D}}`
/// is `A`, `b::C` and `b::D`. `group` is what lies inside the outer braces.
fn flatten_group(group: &str, prefix: &str, out: &mut Vec<String>) {
    let (mut depth, mut start) = (0, 0);
    let mut parts = Vec::new();
    for (at, c) in group.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(&group[start..at]);
                start = at + 1;
            },
            _ => {},
        }
    }
    parts.push(&group[start..]);
    for part in parts.into_iter().map(str::trim).filter(|part| !part.is_empty()) {
        match (part.find('{'), part.rfind('}')) {
            (Some(open), Some(close)) => {
                let head = part[..open].trim().trim_end_matches("::");
                flatten_group(&part[open + 1..close], &format!("{prefix}{head}::"), out);
            },
            _ => out.push(format!("{prefix}{part}")),
        }
    }
}

/// The paths of `code`'s `use robson_exec::{...};`, when it has one.
fn robson_exec_imports(code: &str) -> Option<Vec<String>> {
    for helper in ["balance_costs::exact", "balance_costs::exact::ExactDecimal"] {
        if code.contains(&format!("use robson_exec::{helper};")) {
            return Some(vec![helper.to_string()]);
        }
    }
    let (marker, prefix) = if code.contains("use robson_exec::balance_costs::{") {
        ("use robson_exec::balance_costs::{", "balance_costs::")
    } else {
        ("use robson_exec::{", "")
    };
    let at = code.find(marker)?;
    let body = &code[at + marker.len()..];
    let mut depth = 1;
    let close = body.char_indices().find_map(|(at, c)| {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            _ => {},
        }
        (depth == 0).then_some(at)
    })?;
    let mut items = Vec::new();
    flatten_group(&body[..close], prefix, &mut items);
    items.sort();
    Some(items)
}

/// Contracts a spot file may name only when its allow-list holds them.
const CONTRACTS: [&str; 15] = [
    "ExecError",
    "OrderResult",
    "OrderLookup",
    "Venue",
    "TradingPort",
    "AccountPort",
    "InventoryPort",
    "SettlementPort",
    "FundingPort",
    "MarketDataPort",
    "TradeFeedPort",
    "TradeStream",
    "TradeFeedMessage",
    "OhlcvPort",
    "CandleInterval",
];

/// How `code`, the code of the spot production file `file`, crosses the port
/// boundary. `robson_exec` may appear once, in a `use robson_exec::{...};`
/// of exactly the file's allowed items, and only in an allow-listed file; no
/// contract outside the allow-list is named at all.
fn port_contract_violations(file: &str, code: &str) -> Vec<String> {
    let allowed: &[&str] = PORT_ITEMS
        .iter()
        .find(|(name, _)| *name == file)
        .map_or(&[], |(_, items)| items);
    let mut violations = Vec::new();
    let uses = code
        .match_indices("robson_exec")
        .filter(|(at, found)| {
            !code[..*at].chars().next_back().is_some_and(is_ident)
                && !code[at + found.len()..].chars().next().is_some_and(is_ident)
        })
        .count();
    // 8g's pure scalar and metadata boundaries are not ports or activation seams.
    // Allow only these exact imports in their designated input boundaries.
    let pure: &[&str] = match file {
        "records.rs" | "rest.rs" | "rules.rs" => &["balance_costs::exact"],
        "market_data.rs" | "ohlcv.rs" => &["balance_costs::exact::ExactDecimal"],
        "sizing_inputs.rs" => &[
            "balance_costs::CostIdentity",
            "balance_sizing::LotLimits",
            "balance_sizing::NotionalLimits",
            "balance_sizing::ObservationRef",
            "balance_sizing::PriceLimits",
            "balance_sizing::SizingError",
            "balance_sizing::SizingRules",
            "venue::VenueId",
        ],
        "costs.rs" => &[
            "balance_costs::CommissionComponents",
            "balance_costs::CostCandidate",
            "balance_costs::CostError",
            "balance_costs::CostIdentity",
        ],
        _ => &[],
    };
    let imported = robson_exec_imports(code);
    let ports = imported.as_ref().map(|items| {
        items
            .iter()
            .filter(|item| !pure.contains(&item.as_str()))
            .cloned()
            .collect::<Vec<_>>()
    });
    let mut expected: Vec<String> = allowed.iter().map(|item| item.to_string()).collect();
    expected.sort();
    if allowed.is_empty() && uses == 0 {
        // A reader may have no exec import at all.
    } else if uses != 1 || ports.as_ref() != Some(&expected) {
        violations.push(format!(
            "takes {imported:?} from robson_exec, not {expected:?} plus its exact scalar helper"
        ));
    }
    // A contract is allowed by its own name, whatever path the import took.
    let names: Vec<&str> =
        allowed.iter().map(|item| item.rsplit("::").next().unwrap_or(item)).collect();
    for contract in CONTRACTS.iter().filter(|contract| !names.contains(contract)) {
        if has_word(code, contract) {
            violations.push(format!("names {contract}"));
        }
    }
    violations
}

#[test]
fn the_matchers_find_what_they_look_for() {
    assert!(has_word("let r = SpotRestReader::new(c);", "SpotRestReader"));
    assert!(!has_word("BinanceSpotRestReaderX", "SpotRestReader"));
    for reaching in [
        "use robson_connectors::binance::spot::SpotRestReader;",
        "use robson_connectors::binance::spot as s;",
        "use robson_connectors::binance::{spot, usdm};",
        "use robson_connectors::binance::{usdm::X, spot::Y};",
        "let r = spot::SpotRestReader::new(c);",
    ] {
        assert!(reaches_spot(reaching), "{reaching}");
    }
    for not_reaching in [
        "pub mod spot;",
        "let spot = FeedKey::new(VenueId::new(\"binance:spot\"), s);",
        "ROBSON_VENUE=binance_spot",
        "binance_spot::x",
        "use robson_connectors::binance::{usdm, Endpoints};",
    ] {
        assert!(!reaches_spot(not_reaching), "{not_reaching}");
    }

    for spot_endpoint in [
        "wss://stream.binance.com:9443",
        "wss://stream.binance.com:443/ws/btcusdt@aggTrade",
        "https://api.binance.com/api/v3/klines?symbol=BTCUSDT",
        "SpotRead::public(\"/api/v3/klines\", 2)",
    ] {
        assert!(names_spot_endpoint(spot_endpoint), "{spot_endpoint}");
    }
    for elsewhere in [
        "wss://fstream.binance.com/market",
        "wss://stream.binancefuture.com",
        "/fapi/v1/klines",
        "/api/v3/exchangeInfo",
    ] {
        assert!(!names_spot_endpoint(elsewhere), "{elsewhere}");
    }

    let names = spot_type_names();
    for expected in [
        "BinanceSpotTradeFeed",
        "BinanceSpotOhlcv",
        "SPOT_MARKET_WS_ENDPOINT",
        "SpotRestReader",
        "SpotRead",
        "SpotReadError",
        "SpotOrderRef",
        "SpotSymbolRules",
        "SpotAccount",
        "SpotOrderRecord",
        "SpotTrade",
        "SpotTradesQuery",
        "SpotTradesRead",
        "SpotTradeSet",
        "SpotCommission",
        "MY_TRADES_MAX_PAGES",
        "BinanceSpotAdapter",
        "SPOT_FINALITY",
        "SpotTradePage",
        "SpotRulesCache",
        "SpotRulesError",
        "SpotWrite",
        "SPOT_STP_MODE",
        "SpotOrderAnswer",
        "SpotFill",
        "SpotCancelAnswer",
    ] {
        assert!(names.iter().any(|name| name == expected), "{expected} in {names:?}");
    }
}

/// Nested `use` groups flatten to paths, whatever their layout.
#[test]
fn a_use_group_flattens_to_its_paths() {
    let code = "use robson_exec::{\n    gate::OperationGate,\n    venue::{\n        TradingPort, \
                Venue,\n    },\n    ExecError,\n};\nfn f() {}";
    assert_eq!(
        robson_exec_imports(code),
        Some(vec![
            "ExecError".to_string(),
            "gate::OperationGate".to_string(),
            "venue::TradingPort".to_string(),
            "venue::Venue".to_string(),
        ])
    );
    assert_eq!(robson_exec_imports("use robson_exec::*;"), None);
}

/// 8c-2's venue and 8c-3a's order path each take their exact list: nothing
/// missing, nothing more, no glob, no inline path, and no feed or klines
/// contract. Neither list is any other file's.
#[test]
fn the_venue_and_the_order_path_take_exactly_their_own_items() {
    let group = |items: &[&str]| format!("use robson_exec::{{{}}};", items.join(", "));
    for owner in ["exchange.rs", "trading.rs"] {
        let (_, items) = PORT_ITEMS.iter().find(|(file, _)| *file == owner).unwrap();
        assert_eq!(port_contract_violations(owner, &group(items)), Vec::<String>::new());
        let fewer = &items[1..];
        let more: Vec<&str> = items.iter().copied().chain(["venue::observe_account"]).collect();
        let mut crossing = vec![
            group(fewer),
            group(&more),
            "use robson_exec::*;".to_string(),
            format!("{}\nfn f(_: robson_exec::gate::OperationGate) {{}}", group(items)),
        ];
        for contract in [
            "TradeFeedPort",
            "TradeStream",
            "TradeFeedMessage",
            "OhlcvPort",
            "MarketDataPort",
        ] {
            crossing.push(format!("{}\nfn f(_: &dyn {contract}) {{}}", group(items)));
        }
        for code in crossing {
            assert!(!port_contract_violations(owner, &code).is_empty(), "{owner} admits {code}");
        }
        // Its items are nobody else's: 8a's readers, the projection, the
        // cache, and the other of the two.
        for file in ["rest.rs", "rules.rs", "cache.rs", "records.rs", "trades.rs"]
            .into_iter()
            .chain(["exchange.rs", "trading.rs"].into_iter().filter(|file| *file != owner))
        {
            assert!(!port_contract_violations(file, &group(items)).is_empty(), "{file}");
        }
    }
}

/// One exact cross-crate HTTP fixture is compiled only by this test gate.
/// This does not excuse other files or claim a general Rust reachability proof.
fn isolated_observation_fixture(owner: &str, fixture: &str, references: &[PathBuf]) -> bool {
    const NAME: &str = "operation_observation_http_tests.rs";
    const GATE: &str = "#[cfg(all(test, feature = \"crash-points\"))]\n#[path = \"operation_observation_http_tests.rs\"]\nmod http_tests;";
    fixture.starts_with("#![cfg(all(test, feature = \"crash-points\"))]\n")
        && owner.matches(GATE).count() == 1
        && owner.matches(NAME).count() == 1
        && references.len() == 1
        && references[0].ends_with("robsond/src/operation_observation.rs")
}

#[test]
fn the_observation_fixture_exception_requires_its_test_gate_and_only_include() {
    let gate = "#[cfg(all(test, feature = \"crash-points\"))]\n#[path = \"operation_observation_http_tests.rs\"]\nmod http_tests;";
    let fixture = "#![cfg(all(test, feature = \"crash-points\"))]\n";
    let owner = PathBuf::from("robsond/src/operation_observation.rs");
    assert!(isolated_observation_fixture(gate, fixture, std::slice::from_ref(&owner)));
    assert!(!isolated_observation_fixture(
        &gate.replace("all(test, ", "all("),
        fixture,
        std::slice::from_ref(&owner)
    ));
    assert!(!isolated_observation_fixture(gate, "", std::slice::from_ref(&owner)));
    assert!(!isolated_observation_fixture(gate, fixture, &[
        owner.clone(),
        PathBuf::from("robsond/src/main.rs")
    ]));
    assert!(!isolated_observation_fixture(
        &format!("{gate}\ninclude!(\"operation_observation_http_tests.rs\");"),
        fixture,
        &[owner]
    ));
}

fn clock_references(text: &str) -> impl Iterator<Item = &str> {
    text.lines().map(str::trim).filter(|line| {
        has_word(line, "PreparedSpotTime")
            || has_word(line, "prepare_spot_time")
            || line.contains("/api/v3/time")
    })
}

fn n5_reference_lines(path: &Path) -> &'static [&'static str] {
    match path.to_str() {
        Some("robson-exec/src/balance_costs/terms.rs") => {
            &[r#"const API_SOURCE: &str = "binance:spot /api/v3/account/commission";"#]
        },
        Some("robson-testkit/src/fake_spot_venue_tests.rs") => &[
            r#"let (status, _) = get(&venue, "/api/v3/account/commission", "symbol=BTCUSDT&timestamp=1").await;"#,
            r#"&& unserved[1].starts_with("GET /api/v3/account/commission?")"#,
        ],
        Some("robson-connectors/src/binance_rest.rs") => &[
            r#"const ENDPOINT: &str = "/api/v3/account/commission";"#,
            r#"client.bind_spot_commission(single_shot().unwrap(), "BTCUSDT", 1_800_000_000_000);"#,
        ],
        Some("robsond/src/venue_clock_owner/commission.rs") => &[
            "use robson_connectors::binance::spot::PreparedSpotCommission;",
            "JoinHandle<Result<PreparedSpotCommission, BinanceRestError>>;",
            ") -> Result<PreparedSpotCommission, TimeError> {",
            "client.prepare_spot_commission(&symbol)",
        ],
        Some("robsond/src/venue_budget/n5_claim/commission.rs") => &[
            "use robson_connectors::{binance::spot::PreparedSpotCommission, BinanceRestClient};",
            "prepared: PreparedSpotCommission,",
            r#"b"GET /api/v3/account/commission".as_slice(),"#,
        ],
        Some("robsond/src/venue_budget/n5_claim/response.rs") => &[
            "use robson_connectors::binance::spot::SpotCommission;",
            "let parsed: SpotCommission =",
        ],
        _ => &[],
    }
}

/// 8k-2's BTCUSDT base detector (robsond's `balance_reconciliation`, inert:
/// no production caller) classifies the ACCOUNT record this module parses.
/// Its classifier takes the record type, never a reader, transport or
/// endpoint; its unit tests build that record. 8k-3a's ACCOUNT-only
/// classification takes it the same way, and its capture holds it as the
/// receipt's body; 8k-3b's attempt holds the triple's order and list
/// records as its port returns them. Exactly these lines, in exactly these
/// files.
fn detector_reference_lines(path: &Path) -> &'static [&'static str] {
    match path.to_str() {
        Some("robsond/src/balance_reconciliation/classify.rs") => &[
            "use robson_connectors::binance::spot::SpotAccount;",
            "account: &SpotAccount,",
            "account: &SpotAccount,",
            "account: &SpotAccount,",
        ],
        Some("robsond/src/balance_reconciliation/capture.rs") => &[
            "use robson_connectors::binance::spot::SpotAccount;",
            "pub(crate) body: SpotAccount,",
        ],
        Some("robsond/src/balance_reconciliation/attempt.rs") => &[
            "use robson_connectors::binance::spot::{SpotOpenOrderList, SpotOrderRecord};",
            "pub(crate) orders: Vec<SpotOrderRecord>,",
            "pub(crate) lists: Vec<SpotOpenOrderList>,",
        ],
        Some("robsond/src/balance_reconciliation/tests.rs") => &[
            "use robson_connectors::binance::spot::{SpotAccount, SpotAccountBalance};",
            "fn account(balances: &[(&str, Decimal, Decimal)]) -> SpotAccount {",
            "SpotAccount {",
            ".map(|(asset, free, locked)| SpotAccountBalance {",
            "fn btc(free: Decimal, locked: Decimal) -> SpotAccount {",
            "fn classify(&self, account: &SpotAccount) -> Classification {",
        ],
        _ => &[],
    }
}

/// PS-4's prepared read transport: outside this module, exactly its signer's
/// definition in the REST client and the lines of its one owner, PS-5b's
/// budgeted read owner (no production caller until PS-6).
fn read_reference_lines(path: &Path) -> &'static [&'static str] {
    match path.to_str() {
        Some("robsond/src/cutover_observation.rs") => &[
            "use robson_connectors::binance::spot::{",
            "SpotAccount, SpotAccountBalance, SpotPreparedRead, SpotReadBody,",
            "let ReadBody::Closed(SpotReadBody::Account(account)) = &receipt.body else {",
            "if receipt.read != Read::Closed(SpotPreparedRead::Account) || receipt.status != 200 {",
            "fn holdings(account: &SpotAccount, pair: &Symbol) -> Result<Decimal, ObservationRefusal> {",
            "account: &'a SpotAccount,",
            ") -> impl Iterator<Item = &'a SpotAccountBalance> {",
        ],
        Some("robson-connectors/src/binance_rest.rs") => &["pub(crate) fn bind_spot_read("],
        // PS-5b: the read owner, its exact lines.
        Some("robsond/src/venue_clock_owner/reads.rs") => &[
            "use robson_connectors::binance::spot::{",
            "PreparedSpotCommission, PreparedSpotRead, SpotCommission, SpotPreparedRead, SpotReadBody,",
            "SPOT_COMMISSION_BODY_CAP, SPOT_OPERATED_SYMBOL,",
            "Closed(SpotPreparedRead),",
            "Closed(SpotReadBody),",
            "Commission(SpotCommission),",
            "Read(PreparedSpotRead),",
            "Commission(PreparedSpotCommission),",
            "Self::Closed(SpotPreparedRead::Account) => ReadKind::Account,",
            "Self::Closed(SpotPreparedRead::OperatedOpenOrders) => ReadKind::OperatedOpenOrders,",
            "Self::Closed(SpotPreparedRead::OpenOrderLists) => ReadKind::OpenOrderLists,",
            "Self::Closed(SpotPreparedRead::ExchangeInfo) => ReadKind::ExchangeInfo,",
            "Self::Closed(SpotPreparedRead::Kline { .. }) => ReadKind::Kline,",
            "Self::Commission => SPOT_COMMISSION_BODY_CAP,",
            "SpotPreparedRead::Account,",
            "SpotPreparedRead::OperatedOpenOrders,",
            "SpotPreparedRead::OpenOrderLists,",
            "self.one(Read::Closed(SpotPreparedRead::Account), Some(&signed?), deadline)",
            "self.single(Read::Closed(SpotPreparedRead::ExchangeInfo), deadline).await",
            "self.single(Read::Closed(SpotPreparedRead::Kline { start_ms }), deadline).await",
            "Read::Closed(read) => client.prepare_spot_read(read).map(Prepared::Read),",
            "Read::Commission => robson_domain::Symbol::from_pair(SPOT_OPERATED_SYMBOL)",
            "client.prepare_spot_commission(&pair).map(Prepared::Commission)",
            "if status != 200 && !matches!(read, Read::Closed(SpotPreparedRead::Kline { .. })) {",
            "Read::Commission => serde_json::from_slice::<SpotCommission>(&body)",
            ".filter(|commission| commission.symbol == SPOT_OPERATED_SYMBOL)",
            // 5a: the binding of 8p-4's mark venue, its kline read and body.
            "let read = Read::Closed(SpotPreparedRead::Kline { start_ms });",
            "ReadBody::Closed(SpotReadBody::Kline(rows)) => Ok((receipt.status, rows)),",
            // C-1b: the certificate's inventory and C1's order types, mapped
            // where the read bodies are named.
            "ReadBody::Closed(SpotReadBody::Account(body)),",
            "ReadBody::Closed(SpotReadBody::OpenOrders(open)),",
            "ReadBody::Closed(SpotReadBody::OpenOrderLists(listed)),",
            "ReadBody::Closed(SpotReadBody::Rules(rules)) => Ok(rules.order_types.clone()),",
        ],
        _ => &[],
    }
}

/// 8m-6's sealed constructor of the non-trading Spot daemon: exactly its
/// import, its type and its three constructions, in the factory only. Its
/// client closing and the daemon's construction are `robsond`'s PS-6 guards'.
fn selection_reference_lines(path: &Path) -> &'static [&'static str] {
    match path.to_str() {
        Some("robsond/src/venue.rs") => &[
            "use robson_connectors::binance::spot::{",
            "BinanceSpotAdapter, BinanceSpotOhlcv, BinanceSpotTradeFeed,",
            "pub type SpotDaemon = crate::Daemon<BinanceSpotAdapter, robson_store::MemoryStore>;",
            "let venue = Arc::new(BinanceSpotAdapter::non_trading(Arc::clone(&client))?);",
            "let ohlcv = Arc::new(BinanceSpotOhlcv::new(Arc::clone(&client))?);",
            "let feed = Arc::new(BinanceSpotTradeFeed::new());",
        ],
        _ => &[],
    }
}

/// C-7's loopback venue of the rehearsal through the real `robsond`
/// (`robson_testkit::spot_rehearsal_venue`, test code of the dev-only crate):
/// it answers the klines and commission reads by path, so exactly these two
/// constant lines name them, in that file only; its TIME line is the clock
/// allowance's.
fn rehearsal_reference_lines(path: &Path) -> &'static [&'static str] {
    match path.to_str() {
        Some(REHEARSAL_VENUE) => &[
            r#"const KLINES: &str = "/api/v3/klines";"#,
            r#"const COMMISSION: &str = "/api/v3/account/commission";"#,
        ],
        _ => &[],
    }
}

const REHEARSAL_VENUE: &str = "robson-testkit/src/spot_rehearsal_venue.rs";

fn strip_n5_references(path: &Path, text: &str) -> String {
    let mut allowed = [
        n5_reference_lines(path),
        detector_reference_lines(path),
        read_reference_lines(path),
        selection_reference_lines(path),
        rehearsal_reference_lines(path),
    ]
    .concat();
    text.lines()
        .filter(|line| {
            if let Some(i) = allowed.iter().position(|expected| *expected == line.trim()) {
                allowed.remove(i);
                false
            } else {
                true
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Package 3's order-writer inventory (robsond/tests/venue_ledger_pg.rs,
/// `order_ledger_has_no_production_callers`) names the physical recovery
/// fixture once, as data, to prove its declaration test-only: it neither
/// declares nor includes it, so it is not a second inclusion site. Only that
/// file, and only so, is not counted as a reference.
fn names_only_as_data(path: &Path, text: &str, inclusion: &str) -> bool {
    path.ends_with("robsond/tests/venue_ledger_pg.rs")
        && text.matches(inclusion).count() == 1
        && !text.contains(&format!("#[path = {inclusion}]"))
        && !["include!(", "include_str!(", "include_bytes!("]
            .iter()
            .any(|form| text.contains(&format!("{form}{inclusion}")))
}

fn isolated_test_fixture(
    owner: &str,
    fixture: &str,
    name: &str,
    module: &str,
    cfg: &str,
    reference_paths: &[PathBuf],
    owner_path: &Path,
) -> bool {
    let parent_cfg = cfg.replacen("#![", "#[", 1);
    let gate = format!("{parent_cfg}#[path = \"{name}\"]\n{module};");
    fixture.starts_with(cfg)
        && owner.matches(&gate).count() == 1
        && owner.matches(name).count() == 1
        && reference_paths.len() == 1
        && reference_paths[0].as_path() == owner_path
}

fn outside_spot_violations(path: &Path, text: &str, names: &[String]) -> Vec<String> {
    let allowed_clock_references: &[&str] = match path.to_str() {
        Some("robsond/src/venue_clock_http.rs") => &[
            "use robson_connectors::binance::spot::PreparedSpotTime;",
            "prepared: PreparedSpotTime,",
        ],
        Some("robsond/src/venue_clock_owner.rs") => &[
            "use robson_connectors::{binance::spot::PreparedSpotTime, BinanceRestClient, BinanceRestError};",
            "preparation: Option<JoinHandle<Result<PreparedSpotTime, BinanceRestError>>>,",
            "client.prepare_spot_time()",
        ],
        Some("robsond/src/venue_clock_owner/pg_tests/http.rs") => {
            &[r#"ensure!(request.lines().next() == Some("GET /api/v3/time HTTP/1.1"));"#]
        }
        Some(REHEARSAL_VENUE) => &[r#"const TIME: &str = "/api/v3/time";"#],
        _ => &[],
    };
    let mut found = Vec::new();
    if !clock_references(text).eq(allowed_clock_references.iter().copied()) {
        found.push("uses Spot TIME outside its approved source lines".into());
    }

    // Remove only the approved import. The rest of each clock file still
    // goes through the same reachability, endpoint and type checks.
    let without_import;
    let text = match allowed_clock_references.first() {
        Some(import) if import.starts_with("use ") => {
            without_import = text.replacen(*import, "", 1);
            &without_import
        },
        _ => text,
    };
    let text = strip_n5_references(path, text);
    let text = text.as_str();
    if reaches_spot(text) {
        found.push("reaches binance::spot".into());
    }
    if [
        "PreparedSpotCommission",
        "SignedSpotCommission",
        "prepare_spot_commission",
    ]
    .iter()
    .any(|name| has_word(text, name))
        || text.contains("/api/v3/account/commission")
        || text.contains(".bind_spot_commission(")
    {
        found.push("names a Spot commission path outside its approved source lines".into());
    }
    if [
        "PreparedSpotRead",
        "SpotReadRequest",
        "prepare_spot_read",
        "bind_spot_read",
    ]
    .iter()
    .any(|name| has_word(text, name))
    {
        found.push("names the prepared Spot read transport outside its approved lines".into());
    }
    if names_spot_endpoint(text) {
        found.push("names a spot endpoint".into());
    }
    for name in names.iter().filter(|name| has_word(text, name)) {
        found.push(format!("names {name}"));
    }
    found
}

/// C-7's rehearsal allowance clears exactly its three constant lines in
/// exactly the testkit's loopback: the same lines elsewhere, or one more
/// naming there, still violate.
#[test]
fn rehearsal_allowance_admits_only_the_loopback_s_lines() {
    let names = spot_type_names();
    let venue = Path::new(REHEARSAL_VENUE);
    let lines = [
        r#"const TIME: &str = "/api/v3/time";"#,
        r#"const KLINES: &str = "/api/v3/klines";"#,
        r#"const COMMISSION: &str = "/api/v3/account/commission";"#,
    ];
    let exact = lines.join("\n");
    assert!(outside_spot_violations(venue, &exact, &names).is_empty(), "{exact}");
    for elsewhere in [
        "robson-testkit/src/fake_spot_venue.rs",
        "robsond/tests/spot_selection_main.rs",
    ] {
        assert!(!outside_spot_violations(Path::new(elsewhere), &exact, &names).is_empty());
        for line in lines {
            assert!(
                !outside_spot_violations(Path::new(elsewhere), line, &names).is_empty(),
                "{line}"
            );
        }
    }
    for more in [
        r#"let path = "/api/v3/klines";"#,
        r#"let path = "/api/v3/time";"#,
        r#"let path = "/api/v3/account/commission";"#,
        "use robson_connectors::binance::spot::SpotAccount;",
    ] {
        let wider = format!("{exact}\n{more}");
        assert!(!outside_spot_violations(venue, &wider, &names).is_empty(), "{more}");
    }
}

/// The selection allowance clears exactly its lines in exactly the factory:
/// the same lines elsewhere, or one more construction there, still violate.
#[test]
fn selection_allowance_admits_only_the_factory_s_lines() {
    let names = spot_type_names();
    let factory = Path::new("robsond/src/venue.rs");
    let exact = selection_reference_lines(factory).join("\n");
    assert!(outside_spot_violations(factory, &exact, &names).is_empty(), "{exact}");
    let main = Path::new("robsond/src/main.rs");
    assert!(!outside_spot_violations(main, &exact, &names).is_empty());
    let more = format!("{exact}\nlet other = BinanceSpotAdapter::non_trading(client);");
    assert!(!outside_spot_violations(factory, &more, &names).is_empty());
    let legacy = format!("{exact}\nlet open = BinanceSpotAdapter::new(client);");
    assert!(!outside_spot_violations(factory, &legacy, &names).is_empty());
}

#[test]
fn commission_allowance_admits_only_its_named_owner_and_test_gates() {
    let paths = [
        "robsond/src/venue_clock_owner/commission.rs",
        "robsond/src/venue_budget/n5_claim/commission.rs",
        "robsond/src/venue_budget/n5_claim/response.rs",
    ];
    let names = spot_type_names();
    let other = Path::new("robsond/src/venue.rs");
    for owner in paths.map(Path::new) {
        let exact = n5_reference_lines(owner).join("\n");
        assert!(outside_spot_violations(owner, &exact, &names).is_empty());
        assert!(!outside_spot_violations(other, &exact, &names).is_empty());
        assert!(!outside_spot_violations(owner, &format!("{exact}\n{exact}"), &names).is_empty());
    }

    let cfg = "#![cfg(all(test, feature = \"crash-points\"))]\n";
    let gate = "#[cfg(all(test, feature = \"crash-points\"))]\n#[path = \"commission_tests.rs\"]\nmod tests;";
    let owner = PathBuf::from(paths[1]);
    let check = |gate, fixture, references: &[PathBuf]| {
        isolated_test_fixture(
            gate,
            fixture,
            "commission_tests.rs",
            "mod tests",
            cfg,
            references,
            &owner,
        )
    };
    let only = std::slice::from_ref(&owner);
    assert!(check(gate, cfg, only));
    assert!(!check(gate, "", only));
    assert!(!check(gate.split_once('\n').unwrap().1, cfg, only));
    assert!(!check(gate, cfg, &[owner.clone(), other.to_owned()]));
}

/// The 8k-2 detector's allowance admits exactly its lines in its two files:
/// the same lines elsewhere, twice, or with any other Spot path or name are
/// still found.
#[test]
fn detector_allowance_admits_only_its_named_lines() {
    let names = spot_type_names();
    let workspace = crate_dir().parent().unwrap();
    let other = Path::new("robsond/src/venue.rs");
    for owner in [
        "robsond/src/balance_reconciliation/classify.rs",
        "robsond/src/balance_reconciliation/tests.rs",
        "robsond/src/balance_reconciliation/capture.rs",
        "robsond/src/balance_reconciliation/attempt.rs",
    ]
    .map(Path::new)
    {
        let text = fs::read_to_string(workspace.join(owner)).unwrap();
        assert!(outside_spot_violations(owner, &text, &names).is_empty(), "{}", owner.display());
        let exact = detector_reference_lines(owner).join("\n");
        assert!(outside_spot_violations(owner, &exact, &names).is_empty());
        assert!(!outside_spot_violations(other, &exact, &names).is_empty());
        assert!(!outside_spot_violations(owner, &format!("{exact}\n{exact}"), &names).is_empty());
        for extra in [
            "use robson_connectors::binance::spot::SpotRestReader;",
            "let account: SpotAccount = read().await;",
            "binance::spot::build_venue();",
        ] {
            let widened = format!("{text}\n{extra}");
            assert!(!outside_spot_violations(owner, &widened, &names).is_empty(), "{extra}");
        }
    }
}

#[test]
fn the_clock_allowance_keeps_other_spot_paths_and_time_callers_closed() {
    let names = spot_type_names();
    let workspace = crate_dir().parent().unwrap();
    let clock = Path::new("robsond/src/venue_clock_owner.rs");
    let owner = fs::read_to_string(workspace.join(clock)).unwrap();
    assert!(outside_spot_violations(clock, &owner, &names).is_empty());
    let outside = Path::new("robsond/src/venue.rs");
    for extra in [
        "use robson_connectors::binance::spot::PreparedSpotTime;",
        "client.prepare_spot_time();",
        "binance::spot::build_venue();",
        r#"transport.get("/api/v3/time");"#,
    ] {
        assert!(!outside_spot_violations(outside, extra, &names).is_empty(), "{extra}");
        assert!(
            !outside_spot_violations(clock, &format!("{owner}\n{extra}"), &names).is_empty(),
            "{extra}",
        );
    }
}

/// SD12 points 2 and 4: every production path outside `binance/spot/` remains
/// scanned. The pagination fixture exception requires its test-only gate and
/// sole inclusion site.
#[test]
fn nothing_outside_the_spot_module_names_it() {
    let workspace = crate_dir().parent().unwrap();
    let spot = spot_dir();
    let mut files = Vec::new();
    rust_files(workspace, &mut files);
    let outside: Vec<PathBuf> = files.into_iter().filter(|path| !path.starts_with(&spot)).collect();
    // The scan sees the factory and the daemon, not only this crate, and
    // package 5a's owners, one line each:
    for must in [
        "robsond/src/venue.rs",
        "robsond/src/main.rs",
        "robson-connectors/src/lib.rs",
        // 8k-1 B: the foreign-lock fence and its release refusal;
        "robson-exec/src/order_journal.rs",
        "robsond/src/api.rs",
        // 8k-2: the inert detector (its classifier's exact lines only);
        "robsond/src/balance_reconciliation/mod.rs",
        "robsond/src/balance_reconciliation/snapshot.rs",
        "robsond/src/balance_reconciliation/classify.rs",
        // 8k-3a: its capture (the receipt body's exact lines only);
        "robsond/src/balance_reconciliation/capture.rs",
        "robsond/src/balance_reconciliation/pg_tests.rs",
        // 8k-3b: its attempt (the triple's record lines only);
        "robsond/src/balance_reconciliation/attempt.rs",
        // 8k-3c: its route and the route's tests (no Spot item);
        "robsond/src/balance_reconciliation/route.rs",
        "robsond/src/balance_reconciliation/pg_tests/routing.rs",
        // 8l-1, 8p-1 and 8m-1: the bounded routes of migrations 46 to 56;
        "robson-db/src/bounded_migration.rs",
        // 8l-2: the settlement barrier and the gate's pending slot;
        "robsond/src/venue_ledger_store/settlement.rs",
        "robson-exec/src/gate/pending_execution.rs",
        // 8l-4a: the balance accounting context;
        "robsond/src/balance_accounting.rs",
        // 8l-4b: the projector's accounting step and the worker passing it.
        "robson-projector/src/accounting.rs",
        "robsond/src/projection_worker.rs",
    ] {
        assert!(outside.iter().any(|path| path.ends_with(must)), "{must} not scanned");
    }

    let owner = fs::read_to_string(workspace.join("robsond/src/operation_observation.rs")).unwrap();
    let references: Vec<PathBuf> = outside
        .iter()
        .filter(|path| {
            fs::read_to_string(path)
                .unwrap()
                .contains("\"operation_observation_http_tests.rs\"")
        })
        .cloned()
        .collect();
    let fixture =
        fs::read_to_string(workspace.join("robsond/src/operation_observation_http_tests.rs"))
            .unwrap();
    let fixture_isolated = isolated_observation_fixture(&owner, &fixture, &references);
    let daemon_dir = workspace.join("robsond/src");
    let n5_dir = daemon_dir.join("venue_budget/n5_claim");
    let connector_dir = crate_dir().join("src");
    let clock_dir = daemon_dir.join("venue_clock_owner");
    let daemon_tests_dir = workspace.join("robsond/tests");
    let cutover_tx2_dir = daemon_dir.join("cutover_tx/tx2");
    let fixtures = [
        (
            cutover_tx2_dir.as_path(),
            "completion_pg_tests.rs",
            "completion.rs",
            "mod pg_tests",
            "#![cfg(all(test, feature = \"postgres\"))]\n",
        ),
        (
            daemon_tests_dir.as_path(),
            "session_bounds_ps6/ps6_spot_source_guards.rs",
            "session_bounds_source.rs",
            "mod ps6_guards",
            "#![cfg(all(test, feature = \"postgres\"))]\n",
        ),
        (
            connector_dir.as_path(),
            "inventory_loopback.rs",
            "lib.rs",
            "pub mod inventory_loopback",
            "#![cfg(any(test, feature = \"crash-points\"))]\n",
        ),
        (
            clock_dir.as_path(),
            "c8_account_http.rs",
            "pg_tests.rs",
            "mod c8_account_http",
            "#![cfg(all(test, feature = \"crash-points\"))]\n",
        ),
        (
            clock_dir.as_path(),
            "c8_attribution.rs",
            "pg_tests.rs",
            "mod c8_attribution",
            "#![cfg(all(test, feature = \"crash-points\"))]\n",
        ),
        (
            connector_dir.as_path(),
            "spot_inventory_wire_tests.rs",
            "binance_rest.rs",
            "mod spot_inventory_wire_tests",
            "#![cfg(all(test, any(test, feature = \"crash-points\")))]\n",
        ),
        (
            daemon_dir.as_path(),
            "order_journal_physical_recovery_pg_tests.rs",
            "order_journal_projected_pg_tests.rs",
            "mod physical_recovery",
            "#![cfg(all(test, feature = \"postgres\"))]\n",
        ),
        // PS-1: the non-trading start's daemon tests build the Spot venue.
        (
            daemon_dir.as_path(),
            "daemon_non_trading_pg_tests.rs",
            "daemon.rs",
            "mod non_trading_pg_tests",
            "#![cfg(all(test, feature = \"postgres\"))]\n",
        ),
        (
            daemon_dir.as_path(),
            "cutover_observation_tests.rs",
            "cutover_observation.rs",
            "mod tests",
            "#![cfg(all(test, feature = \"postgres\"))]\n",
        ),
        (
            clock_dir.as_path(),
            "reads_tests.rs",
            "reads.rs",
            "mod tests",
            "#![cfg(all(test, feature = \"crash-points\"))]\n",
        ),
        // C-3a: the ordinary tick's daemon tests build the Spot venue.
        (
            daemon_dir.as_path(),
            "daemon/ordinary_tick_tests.rs",
            "daemon.rs",
            "mod ordinary_tick_tests",
            "#![cfg(all(test, feature = \"postgres\"))]\n",
        ),
        (
            n5_dir.as_path(),
            "commission_tests.rs",
            "commission.rs",
            "mod tests",
            "#![cfg(all(test, feature = \"crash-points\"))]\n",
        ),
        (
            n5_dir.as_path(),
            "result_tests.rs",
            "tests.rs",
            "mod result_tests",
            "#![cfg(all(test, feature = \"postgres\"))]\n",
        ),
    ];
    for (dir, name, owner_name, module, cfg) in fixtures {
        let owner_path = dir.join(owner_name);
        let owner = fs::read_to_string(&owner_path).unwrap();
        let fixture = fs::read_to_string(dir.join(name)).unwrap();
        let inclusion = format!("\"{name}\"");
        let references: Vec<_> = outside
            .iter()
            .filter(|path| {
                let text = fs::read_to_string(path).unwrap();
                text.contains(&inclusion) && !names_only_as_data(path, &text, &inclusion)
            })
            .cloned()
            .collect();
        assert!(
            isolated_test_fixture(&owner, &fixture, name, module, cfg, &references, &owner_path),
            "fixture {name} is not uniquely test-gated"
        );
    }
    let names = spot_type_names();
    let mut found = Vec::new();
    for path in &outside {
        if fixtures.iter().any(|(dir, name, ..)| path == &dir.join(name)) {
            continue;
        }
        if path.ends_with("robsond/src/operation_observation_http_tests.rs") {
            assert!(fixture_isolated, "observation fixture is not uniquely test-gated");
            assert!(clock_references(&fixture).next().is_none());
            continue;
        }
        let text = fs::read_to_string(path).unwrap();
        let relative = path.strip_prefix(workspace).unwrap();
        for violation in outside_spot_violations(relative, &text, &names) {
            found.push(format!("{}: {violation}", path.display()));
        }
    }
    assert!(found.is_empty(), "the spot read side is reachable: {found:#?}");
}

/// The port check admits each 8b adapter's own port items, exactly, and
/// nothing wider: no other item, no other file, no inline path.
#[test]
fn the_port_allow_list_admits_only_each_adapter_s_own_items() {
    let feed =
        "use robson_exec::{\n    TradeFeedMessage,\n    TradeFeedPort,\n    TradeStream,\n};"
            .to_string();
    let ohlcv = "use robson_exec::{CandleInterval, ExecError, OhlcvPort};".to_string();
    assert_eq!(port_contract_violations("market_data.rs", &feed), Vec::<String>::new());
    assert_eq!(port_contract_violations("ohlcv.rs", &ohlcv), Vec::<String>::new());
    assert_eq!(port_contract_violations("rest.rs", "use crate::x;"), Vec::<String>::new());

    let mut crossing = vec![
        // 8a's readers take nothing, 8b's items included.
        ("rest.rs", "use robson_exec::ExecError;".to_string()),
        ("rest.rs", "use robson_exec::gate::OperationGate;".to_string()),
        ("rest.rs", feed.clone()),
        ("mod.rs", "pub use robson_exec::{OhlcvPort};".to_string()),
        ("trades.rs", "fn f(_: &dyn OhlcvPort) {}".to_string()),
        // Each adapter its own items, exactly.
        ("market_data.rs", String::new()),
        ("market_data.rs", "use robson_exec::{TradeFeedPort, TradeStream};".to_string()),
        (
            "market_data.rs",
            "use robson_exec::{TradeFeedMessage, TradeFeedPort, TradeStream, OhlcvPort};"
                .to_string(),
        ),
        (
            "market_data.rs",
            "use robson_exec::{TradeFeedMessage, TradeFeedPort, TradeStream, venue::Mark};"
                .to_string(),
        ),
        ("market_data.rs", "use robson_exec::*;".to_string()),
        (
            "market_data.rs",
            format!("{feed}\nfn f(_: robson_exec::gate::OperationGate) {{}}"),
        ),
        ("market_data.rs", ohlcv.clone()),
        ("ohlcv.rs", feed.clone()),
        ("ohlcv.rs", String::new()),
        (
            "ohlcv.rs",
            "use robson_exec::{CandleInterval, ExecError, OhlcvPort, OrderResult};".to_string(),
        ),
        (
            "ohlcv.rs",
            "use robson_exec::{CandleInterval, ExecError, OhlcvPort, venue::Mark};".to_string(),
        ),
        ("ohlcv.rs", "use robson_exec::*;".to_string()),
    ];
    // No contract outside the file's allow-list, by whatever path.
    let others = [
        "OrderResult",
        "OrderLookup",
        "Venue",
        "TradingPort",
        "AccountPort",
        "InventoryPort",
        "SettlementPort",
        "FundingPort",
        "MarketDataPort",
    ];
    for contract in others.iter().chain(&["ExecError", "OhlcvPort", "CandleInterval"]) {
        crossing.push(("market_data.rs", format!("{feed}\nfn f(_: &dyn {contract}) {{}}")));
    }
    for contract in others.iter().chain(&["TradeFeedPort", "TradeStream", "TradeFeedMessage"]) {
        crossing.push(("ohlcv.rs", format!("{ohlcv}\nfn f(_: &dyn {contract}) {{}}")));
    }
    for (file, code) in crossing {
        assert!(!port_contract_violations(file, &code).is_empty(), "{file} admits {code}");
    }
}

/// SD12 point 1 is retained: 8g1a permits only the pure exact scalar helper
/// at named input boundaries, without adding a port, runtime caller or factory
/// reachability. All adapters retain their existing exact port lists.
#[test]
fn exact_scalar_imports_do_not_open_any_extra_port_or_runtime_path() {
    for file in ["records.rs", "rules.rs", "rest.rs"] {
        let helper = "use robson_exec::balance_costs::exact;";
        assert!(port_contract_violations(file, helper).is_empty());
        for extra in [
            "use robson_exec::gate::OperationGate;",
            "fn f(_: &dyn AccountPort) {}",
        ] {
            assert!(!port_contract_violations(file, &format!("{helper} {extra}")).is_empty());
        }
        assert!(!port_contract_violations(file, "use robson_exec::balance_costs::*;").is_empty());
    }
    assert!(
        !port_contract_violations("cache.rs", "use robson_exec::balance_costs::exact;").is_empty()
    );
}

#[test]
fn pure_cost_handoff_imports_cannot_import_a_runtime_port() {
    let pure = "use robson_exec::balance_costs::{CommissionComponents, CostCandidate, CostError, CostIdentity};";
    assert!(port_contract_violations("costs.rs", pure).is_empty());
    for wrong in [
        "use robson_exec::balance_costs::*;",
        "use robson_exec::{balance_costs::CostCandidate, AccountPort};",
    ] {
        assert!(!port_contract_violations("costs.rs", wrong).is_empty());
    }
    assert!(!port_contract_violations("cache.rs", pure).is_empty());
    assert!(!port_contract_violations(
        "costs.rs",
        &format!("{pure} fn f(_: &dyn TradingPort) {{}}")
    )
    .is_empty());
}

#[test]
fn the_spot_module_uses_no_port_contract_beyond_8b_s_ports() {
    let sources = spot_production_sources();
    for (file, _) in PORT_ITEMS {
        assert!(sources.iter().any(|(path, _)| path.ends_with(file)), "{file} not scanned");
    }
    for (path, text) in sources {
        let file = path.file_name().unwrap().to_string_lossy().into_owned();
        let violations = port_contract_violations(&file, &code_only(&text));
        assert!(violations.is_empty(), "{}: {violations:?}", path.display());
    }
}

/// 8b's adapters read public market data only: the klines through the
/// shared client's unsigned GET, the feed through its `aggTrade`
/// subscription. No spot source names a testnet or futures host.
#[test]
fn the_feed_and_the_klines_read_public_market_data_only() {
    let sources = spot_production_sources();
    let code = |file: &str| {
        let (_, text) = sources
            .iter()
            .find(|(path, _)| path.ends_with(file))
            .unwrap_or_else(|| panic!("{file} not found"));
        code_only(text)
    };
    let ohlcv = code("ohlcv.rs");
    assert!(ohlcv.contains("get_public_spot_answer"));
    for signed in ["get_signed", "build_signed_query", "api_key"] {
        assert!(!ohlcv.contains(signed), "ohlcv.rs contains {signed}");
    }
    let feed = code("market_data.rs");
    assert!(feed.contains("subscribe_agg_trade"));
    for other in [
        "subscribe_user_data",
        "subscribe_ticker",
        "subscribe_kline",
        "listen",
    ] {
        assert!(!feed.contains(other), "market_data.rs contains {other}");
    }
    for (path, text) in &sources {
        for host in ["binance.vision", "binancefuture", "fapi.binance", "fstream"] {
            assert!(!text.contains(host), "{} names {host}", path.display());
        }
    }
}

/// `text` without whitespace.
fn squeezed(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

/// The function a mention that ends `before` sits in, from its `fn` on, and
/// its signature without whitespace.
fn enclosing_function(before: &str) -> Option<(&str, String)> {
    let start = before
        .match_indices("fn ")
        .filter(|(at, _)| !before[..*at].chars().next_back().is_some_and(is_ident))
        .map(|(at, _)| at)
        .last()?;
    let function = &before[start..];
    let signature = squeezed(&function[..function.find('{').unwrap_or(function.len())]);
    Some((function, signature))
}

/// Whether the mention of the POST helper that ends `before`, the code of
/// `trading.rs` up to it, sits inside the argument list of one
/// `ledger.submit(...)` call, in a function that takes
/// `ledger: &SubmitAttemptLedger`.
fn inside_ledger_submit(before: &str) -> bool {
    let Some((function, signature)) = enclosing_function(before) else {
        return false;
    };
    if !signature.contains("ledger:&SubmitAttemptLedger") {
        return false;
    }
    let body = squeezed(function);
    let Some(submit) = body.rfind("ledger.submit(") else {
        return false;
    };
    let mut depth = 1;
    for c in body[submit + "ledger.submit(".len()..].chars() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {},
        }
        if depth == 0 {
            return false;
        }
    }
    true
}

/// How `text`, the spot production file `file`, could send a mutation other
/// than an order through the POST answer helper under the one-attempt ledger
/// or a cancel through the DELETE one outside it: a non-answer form
/// (`.post(`, `post_signed(`, `delete_signed(`, any other verb), the gate or
/// an HTTP client by name, a ledger that is not one-attempt, a helper outside
/// `trading.rs`, a POST there outside `ledger.submit(...)`, or a DELETE there
/// inside it or in a function that takes the ledger.
fn mutation_violations(file: &str, text: &str) -> Vec<String> {
    let mut violations = Vec::new();
    for form in [
        ".post(",
        ".put(",
        ".delete(",
        ".patch(",
        "post_signed(",
        "delete_signed(",
        "reqwest",
        "SubmitAttemptLedger::new(",
    ] {
        if text.contains(form) {
            violations.push(format!("contains {form}"));
        }
    }
    for name in ["post_signed", "delete_signed", "pass_gate"] {
        if has_word(text, name) {
            violations.push(format!("names {name}"));
        }
    }
    if file != "trading.rs" {
        for helper in ["post_signed_answer", "delete_signed_answer"] {
            if has_word(text, helper) {
                violations.push(format!("names {helper} outside trading.rs"));
            }
        }
        return violations;
    }
    let code = code_only(text);
    let mentions = |helper: &'static str| {
        let code = &code;
        code.match_indices(helper)
            .filter(move |(at, _)| {
                !code[..*at].chars().next_back().is_some_and(is_ident)
                    && !code[at + helper.len()..].chars().next().is_some_and(is_ident)
            })
            .map(|(at, _)| at)
    };
    for at in mentions("post_signed_answer") {
        if !inside_ledger_submit(&code[..at]) {
            violations.push("calls post_signed_answer outside SubmitAttemptLedger::submit".into());
        }
    }
    for at in mentions("delete_signed_answer") {
        let takes_ledger = enclosing_function(&code[..at])
            .is_some_and(|(_, signature)| signature.contains("SubmitAttemptLedger"));
        if takes_ledger || inside_ledger_submit(&code[..at]) {
            violations.push("a cancel takes no grant: delete_signed_answer by a ledger".into());
        }
    }
    violations
}

fn prepared_time_mutation_violations(text: &str) -> Vec<String> {
    // The narrow type allowance is bound to the complete transport shape:
    // one opaque builder, one unsigned GET from the single-shot client and
    // one consuming send that returns the response head untouched.
    const APPROVED_TRANSPORT: &str = r#"
use reqwest::{RequestBuilder, Response};
use crate::binance_rest::{single_shot, BinanceRestClient, BinanceRestError};
const ENDPOINT: &str = "/api/v3/time";
pub struct PreparedSpotTime {
    request: RequestBuilder,
}
impl BinanceRestClient {
    pub fn prepare_spot_time(&self) -> Result<PreparedSpotTime, BinanceRestError> {
        let transport = single_shot()?;
        let url = format!("{}{}", self.endpoint_base_url(ENDPOINT), ENDPOINT);
        Ok(PreparedSpotTime { request: transport.get(url) })
    }
}
impl PreparedSpotTime {
    pub async fn send(self) -> reqwest::Result<Response> {
        self.request.send().await
    }
}
#[cfg(test)]
#[path = "time_tests.rs"]
mod tests;
"#;
    let narrowed = text.replacen("use reqwest::{RequestBuilder, Response};", "", 1).replacen(
        "-> reqwest::Result<Response>",
        "-> Result<Response>",
        1,
    );
    let mut violations = mutation_violations("time.rs", &narrowed);
    if !code_only(text).split_whitespace().eq(APPROVED_TRANSPORT.split_whitespace()) {
        violations.push("changes the approved unsigned Spot TIME transport".into());
    }
    violations
}

fn prepared_commission_mutation_violations(text: &str) -> Vec<String> {
    use sha2::{Digest, Sha256};
    // The companion ::bind_spot_commission signer is pinned separately with
    // the other exact transport bodies in binance_rest.rs.
    const EXACT_FIXED_TRANSPORT: &str =
        "db1d5c686bca0ac2fda8a858bb8c8049504fb4907beb03cefcf59e23bd11834b";
    if hex::encode(Sha256::digest(text.as_bytes())) == EXACT_FIXED_TRANSPORT {
        Vec::new()
    } else {
        vec!["changes the fixed signed Spot commission transport".into()]
    }
}

fn prepared_read_mutation_violations(text: &str) -> Vec<String> {
    use sha2::{Digest, Sha256};
    // PS-4's closed read transport, reviewed whole; its signer
    // `bind_spot_read` sits beside the commission binder in binance_rest.rs.
    const EXACT_READ_TRANSPORT: &str =
        "27d156f00c3d9e80cb11dd4292fc19ee2a25b5ad0de15cb57b43c44990632aa4";
    if hex::encode(Sha256::digest(text.as_bytes())) == EXACT_READ_TRANSPORT {
        Vec::new()
    } else {
        vec!["changes the closed Spot read transport".into()]
    }
}

/// PS-4: the read transport is admitted byte for byte; another client, a
/// mutation verb, a resend or another signer is not.
#[test]
fn the_read_transport_allowance_rejects_changed_send_or_client() {
    let original = include_str!("read_send.rs");
    assert!(prepared_read_mutation_violations(original).is_empty());
    assert!(
        !mutation_violations("read_send.rs", original).is_empty(),
        "it holds a transport"
    );
    for (before, after) in [
        ("single_shot()?", "reqwest::Client::new()"),
        ("transport.get(url)", "transport.post(url)"),
        ("signer.bind_spot_read(", "signer.bind_spot_commission("),
        (
            "self.transport.execute(self.request)",
            "self.transport.clone().execute(self.request)",
        ),
    ] {
        assert!(original.contains(before), "negative control must change the source: {before}");
        let changed = original.replacen(before, after, 1);
        assert!(!prepared_read_mutation_violations(&changed).is_empty(), "{after}");
    }
}

/// PS-4: outside this module only the signer's definition may name the read
/// transport. The same line elsewhere or twice, or a preparation, type or
/// call by any other line, is found.
#[test]
fn cutover_account_receipt_allowance_is_local_to_its_observer() {
    let owner = Path::new("robsond/src/cutover_observation.rs");
    let other = Path::new("robsond/src/daemon.rs");
    let names = spot_type_names();
    let exact = read_reference_lines(owner).join("\n");
    assert!(outside_spot_violations(owner, &exact, &names).is_empty());
    assert!(!outside_spot_violations(other, &exact, &names).is_empty());
    let widened = format!("{exact}\nuse robson_connectors::binance::spot::SpotRestReader;");
    assert!(!outside_spot_violations(owner, &widened, &names).is_empty());
}

#[test]
fn the_read_allowance_admits_only_its_named_owner() {
    let names = spot_type_names();
    let workspace = crate_dir().parent().unwrap();
    let owner = Path::new("robson-connectors/src/binance_rest.rs");
    let text = fs::read_to_string(workspace.join(owner)).unwrap();
    assert!(outside_spot_violations(owner, &text, &names).is_empty());
    let exact = read_reference_lines(owner).join("\n");
    let other = Path::new("robsond/src/venue.rs");
    assert!(outside_spot_violations(owner, &exact, &names).is_empty());
    assert!(!outside_spot_violations(other, &exact, &names).is_empty());
    let reads = Path::new("robsond/src/venue_clock_owner/reads.rs");
    let owned = fs::read_to_string(workspace.join(reads)).unwrap();
    assert!(outside_spot_violations(reads, &owned, &names).is_empty());
    assert!(
        !outside_spot_violations(other, &read_reference_lines(reads).join("\n"), &names).is_empty()
    );
    assert!(!outside_spot_violations(owner, &format!("{exact}\n{exact}"), &names).is_empty());
    for extra in [
        "let prepared = client.prepare_spot_read(read)?;",
        "fn f(_: PreparedSpotRead) {}",
        "fn f(_: SpotReadRequest) {}",
        "let read = SpotPreparedRead::Account;",
        "self.bind_spot_read(transport, path, None, stamp)",
    ] {
        assert!(!outside_spot_violations(other, extra, &names).is_empty(), "{extra}");
        let widened = format!("{text}\n{extra}");
        assert!(!outside_spot_violations(owner, &widened, &names).is_empty(), "{extra}");
    }
}

#[test]
fn the_commission_transport_allowance_rejects_changed_send_or_client() {
    let original = include_str!("commission_send.rs");
    assert!(prepared_commission_mutation_violations(original).is_empty());
    for (before, after) in [
        ("single_shot()?", "reqwest::Client::new()"),
        ("bind_spot_commission", "bind_spot_order"),
        (
            "self.transport.execute(self.request)",
            "self.transport.clone().execute(self.request)",
        ),
    ] {
        assert!(original.contains(before));
        assert!(!prepared_commission_mutation_violations(&original.replacen(before, after, 1))
            .is_empty());
    }
}

#[test]
fn the_clock_transport_allowance_rejects_changed_target_and_extra_transport() {
    let approved = include_str!("time.rs");
    assert!(prepared_time_mutation_violations(approved).is_empty());
    for (before, after) in [
        ("/api/v3/time", "/api/v3/order"),
        ("single_shot()?", "reqwest::Client::new()"),
        ("transport.get(url)", "transport.post(url)"),
        ("transport.get(url)", "transport.get(url).header(\"X-MBX-APIKEY\", key)"),
        ("self.request.send().await", "another.send().await?; self.request.send().await"),
    ] {
        assert!(approved.contains(before), "negative control must change the source: {before}");
        let changed = approved.replacen(before, after, 1);
        assert!(!prepared_time_mutation_violations(&changed).is_empty(), "{after}");
    }
    assert!(!mutation_violations("rest.rs", approved).is_empty());
}

/// How `text`, the spot production file `file`, could read other than
/// through the client's spot read helpers (encoded, single-shot): a legacy
/// GET helper by name, which signs raw values and follows redirects, or a
/// spot read helper outside the reader (`rest.rs`, both) and the klines
/// (`ohlcv.rs`, the public one).
fn read_violations(file: &str, text: &str) -> Vec<String> {
    let mut violations = Vec::new();
    for legacy in [
        "get_signed_answer",
        "get_public_answer",
        "get_signed",
        "get_public",
    ] {
        if has_word(text, legacy) {
            violations.push(format!("names the legacy {legacy}"));
        }
    }
    let allowed: &[&str] = match file {
        "rest.rs" => &["get_signed_spot_answer", "get_public_spot_answer"],
        "ohlcv.rs" => &["get_public_spot_answer"],
        _ => &[],
    };
    for helper in ["get_signed_spot_answer", "get_public_spot_answer"] {
        if !allowed.contains(&helper) && has_word(text, helper) {
            violations.push(format!("names {helper} outside its reader"));
        }
    }
    violations
}

/// The read checker refuses the legacy GET helpers anywhere and the spot
/// read helpers outside their readers, and admits each reader's own.
#[test]
fn the_read_checker_refuses_every_legacy_or_stray_read() {
    let reader = "let a = self.client.get_signed_spot_answer(p, q).await?;\n\
                  let b = self.client.get_public_spot_answer(p, q).await?;";
    assert_eq!(read_violations("rest.rs", reader), Vec::<String>::new());
    let klines = "self.client.get_public_spot_answer(SpotRead::KLINES.path, params)";
    assert_eq!(read_violations("ohlcv.rs", klines), Vec::<String>::new());
    for (file, code) in [
        ("rest.rs", "self.client.get_signed_answer(read.path, params)"),
        ("rest.rs", "self.client.get_public_answer(read.path, params)"),
        ("rest.rs", "self.client.get_signed(read.path, params)"),
        ("ohlcv.rs", "self.client.get_public_answer(SpotRead::KLINES.path, params)"),
        ("ohlcv.rs", "self.client.get_signed_spot_answer(SpotRead::KLINES.path, params)"),
        ("exchange.rs", "self.client.get_signed_spot_answer(p, q)"),
        ("trading.rs", "client.get_public_spot_answer(p, q)"),
    ] {
        assert!(!read_violations(file, code).is_empty(), "{file} admits {code}");
    }
}

/// Every spot read goes through the spot read helpers, from the reader and
/// the klines only, and the reader uses both.
#[test]
fn the_spot_module_reads_only_through_the_spot_read_helpers() {
    let sources = spot_production_sources();
    for (path, text) in &sources {
        let file = path.file_name().unwrap().to_string_lossy().into_owned();
        let violations = read_violations(&file, &code_only(text));
        assert!(violations.is_empty(), "{}: {violations:?}", path.display());
    }
    let (_, rest) = sources.iter().find(|(path, _)| path.ends_with("rest.rs")).unwrap();
    for helper in ["get_signed_spot_answer", "get_public_spot_answer"] {
        assert!(has_word(&code_only(rest), helper), "rest.rs reads through {helper}");
    }
}

/// The checker refuses each way around the ledger, and admits the one way
/// through it. It is a lexical regression check, not a proof over Rust: an
/// eagerly evaluated block inside `submit`'s argument list, sending before
/// `submit` starts, would pass it. Review of the call (a lazy `async` block)
/// is what establishes the path.
#[test]
fn the_mutation_checker_refuses_every_way_around_the_ledger() {
    let through =
        "async fn send(client: &C, ledger: &SubmitAttemptLedger) -> R {\n    ledger\n        \
                   .submit(id, rejection, async {\n            \
                   read(client.post_signed_answer(PATH, params).await)\n        })\n        \
                   .await\n}";
    assert_eq!(mutation_violations("trading.rs", through), Vec::<String>::new());
    let cancel = "async fn cancel(client: &C, symbol: &Symbol, id: u64) -> R {\n    \
                  typed(client.delete_signed_answer(PATH, params).await)\n}";
    assert_eq!(mutation_violations("trading.rs", cancel), Vec::<String>::new());
    let around = [
        // No ledger at all.
        ("trading.rs", "async fn f(client: &C) { client.post_signed_answer(P, p).await }"),
        // After the ledger's call, not inside it.
        (
            "trading.rs",
            "async fn f(client: &C, ledger: &SubmitAttemptLedger) { ledger.submit(i, r, async \
             {}).await; client.post_signed_answer(P, p).await }",
        ),
        (
            "trading.rs",
            "async fn f(client: &C, ledger: &SubmitAttemptLedger) { ledger.submit(i, r, async \
             {}).await.and(client.post_signed_answer(P, p).await) }",
        ),
        // A `submit` on something that is not the ledger parameter.
        (
            "trading.rs",
            "async fn f(client: &C, ledger: &Other) { ledger.submit(i, r, async { \
             client.post_signed_answer(P, p).await }).await }",
        ),
        // The ledger in another function than the call.
        (
            "trading.rs",
            "fn a(ledger: &SubmitAttemptLedger) { ledger.submit(i, r, x) }\nasync fn b(client: \
             &C) { client.post_signed_answer(P, p).await }",
        ),
        // The helper outside trading.rs, even through the ledger.
        (
            "exchange.rs",
            "async fn f(ledger: &SubmitAttemptLedger) { ledger.submit(i, r, async { \
             self.client.post_signed_answer(P, p).await }).await }",
        ),
        // The non-answer forms, the gate, an HTTP client, a plain ledger.
        ("trading.rs", "fn f() { self.client.post(&url) }"),
        ("trading.rs", "fn f() { self.client.post_signed(\"/api/v3/order\", p) }"),
        ("trading.rs", "fn f() { self.client.delete_signed(\"/api/v3/order\", p) }"),
        ("exchange.rs", "fn f() { client.delete_signed_answer(P, p) }"),
        // A cancel through the ledger, or beside it: a cancel takes no grant.
        (
            "trading.rs",
            "async fn f(client: &C, ledger: &SubmitAttemptLedger) { ledger.submit(i, r, async { \
             client.delete_signed_answer(P, p).await }).await }",
        ),
        (
            "trading.rs",
            "async fn f(client: &C, ledger: &SubmitAttemptLedger) { \
             client.delete_signed_answer(P, p).await }",
        ),
        ("trading.rs", "fn f() { client.pass_gate(\"POST\", P) }"),
        ("rest.rs", "use reqwest::Client;"),
        ("exchange.rs", "fn f() -> SubmitAttemptLedger { SubmitAttemptLedger::new(64) }"),
    ];
    for (file, code) in around {
        assert!(!mutation_violations(file, code).is_empty(), "{file} admits {code}");
    }
}

/// An order leaves only through `trading.rs`'s one POST, inside the
/// one-attempt ledger, and a cancel only through its one DELETE, outside it;
/// SD12 point 3 for this module: no configuration key.
#[test]
fn the_spot_module_sends_orders_only_through_the_ledger_and_reads_no_configuration() {
    let sources = spot_production_sources();
    let time = spot_dir().join("time.rs");
    let commission = spot_dir().join("commission_send.rs");
    let read_transport = spot_dir().join("read_send.rs");
    let root = spot_dir().join("mod.rs");
    assert!(sources.len() >= 7, "{} production sources", sources.len());
    for (path, text) in &sources {
        let file = path.file_name().unwrap().to_string_lossy().into_owned();
        let violations = if path == &time {
            prepared_time_mutation_violations(text)
        } else if path == &commission {
            prepared_commission_mutation_violations(text)
        } else if path == &read_transport {
            prepared_read_mutation_violations(text)
        } else {
            let permitted: &[&str] = if path == &root {
                &["pub use time::PreparedSpotTime;"]
            } else {
                &[]
            };
            assert!(
                clock_references(text).eq(permitted.iter().copied()),
                "{} uses Spot TIME outside its approved source lines",
                path.display(),
            );
            mutation_violations(&file, text)
        };
        assert!(violations.is_empty(), "{}: {violations:?}", path.display());
        if path != &read_transport {
            let signs = has_word(text, "bind_spot_read");
            assert!(!signs, "{} signs a closed read outside its transport", path.display());
        }
        for configuration in ["env::var", "std::env", "ROBSON_", "dotenv"] {
            assert!(!text.contains(configuration), "{} reads {configuration}", path.display());
        }
    }
    let code = |file: &str| {
        let (_, text) = sources.iter().find(|(path, _)| path.ends_with(file)).unwrap();
        code_only(text)
    };
    assert_eq!(code("trading.rs").matches("post_signed_answer").count(), 1, "one POST call");
    assert_eq!(code("trading.rs").matches("delete_signed_answer").count(), 1, "one DELETE call");
    assert!(code("exchange.rs").contains("SubmitAttemptLedger::one_attempt("));
}

#[test]
fn pure_sizing_projection_cannot_import_ports_or_wildcards() {
    let pure = "use robson_exec::{balance_costs::CostIdentity,balance_sizing::{LotLimits,NotionalLimits,ObservationRef,PriceLimits,SizingError,SizingRules},venue::VenueId};";
    assert!(port_contract_violations("sizing_inputs.rs", pure).is_empty());
    for wrong in [
        "use robson_exec::balance_sizing::*;",
        "use robson_exec::{balance_sizing::SizingRules,AccountPort};",
    ] {
        assert!(!port_contract_violations("sizing_inputs.rs", wrong).is_empty());
    }
    assert!(!port_contract_violations("cache.rs", pure).is_empty());
    assert!(!port_contract_violations(
        "sizing_inputs.rs",
        &format!("{pure} fn f(_: &dyn TradingPort) {{}} ")
    )
    .is_empty());
}
