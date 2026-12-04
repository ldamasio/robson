//! T8 source guard (PLAN r4 §6), over `robsond/src` production code: the
//! files reached from `lib.rs` and `main.rs`, without comments and without
//! `#[cfg(test)]` items. Every pool and connection is built by a function that
//! applies or inherits the session bounds, only the known sites change the
//! bounds, `main` wires the venue's account kind and runs the self-check before
//! schema readiness, and a position account's pool is exactly the original
//! connect.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Code,
    Literal,
    Comment,
}

fn is_ident(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// End of a string body that starts at `from`, past its closing quote.
fn string_end(bytes: &[u8], mut from: usize) -> usize {
    while from < bytes.len() {
        match bytes[from] {
            b'\\' => from += 2,
            b'"' => return from + 1,
            _ => from += 1,
        }
    }
    bytes.len()
}

/// End of a raw string `r#"…"#` (or `br…`) whose `r` is at `at`, if one starts
/// there.
fn raw_string_end(text: &str, at: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let prefix_ok = at == 0
        || !is_ident(bytes[at - 1])
        || (bytes[at - 1] == b'b' && (at < 2 || !is_ident(bytes[at - 2])));
    if bytes[at] != b'r' || !prefix_ok {
        return None;
    }
    let hashes = bytes[at + 1..].iter().take_while(|b| **b == b'#').count();
    if bytes.get(at + 1 + hashes) != Some(&b'"') {
        return None;
    }
    let close = format!("\"{}", "#".repeat(hashes));
    let body = at + 2 + hashes;
    Some(text[body..].find(&close).map_or(bytes.len(), |end| body + end + close.len()))
}

/// End of a char literal at `at`; `None` for a lifetime.
fn char_end(text: &str, at: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.get(at + 1) == Some(&b'\\') {
        return text.get(at + 3..)?.find('\'').map(|end| at + 3 + end + 1);
    }
    let next = text[at + 1..].chars().next()?;
    let after = at + 1 + next.len_utf8();
    (bytes.get(after) == Some(&b'\'')).then_some(after + 1)
}

fn block_comment_end(text: &str, at: usize) -> usize {
    let bytes = text.as_bytes();
    let (mut depth, mut i) = (0, at);
    while i + 1 < bytes.len() {
        if bytes[i..].starts_with(b"/*") {
            depth += 1;
            i += 2;
        } else if bytes[i..].starts_with(b"*/") {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return i;
            }
        } else {
            i += 1;
        }
    }
    bytes.len()
}

/// The text cut into code, literals and comments.
fn segments(text: &str) -> Vec<(Kind, &str)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let (mut start, mut i) = (0, 0);
    while i < bytes.len() {
        let token = if bytes[i..].starts_with(b"//") {
            Some((Kind::Comment, text[i..].find('\n').map_or(bytes.len(), |end| i + end)))
        } else if bytes[i..].starts_with(b"/*") {
            Some((Kind::Comment, block_comment_end(text, i)))
        } else if bytes[i] == b'"' {
            Some((Kind::Literal, string_end(bytes, i + 1)))
        } else if bytes[i] == b'r' {
            raw_string_end(text, i).map(|end| (Kind::Literal, end))
        } else if bytes[i] == b'\'' {
            char_end(text, i).map(|end| (Kind::Literal, end))
        } else {
            None
        };
        match token {
            Some((kind, end)) => {
                if i > start {
                    out.push((Kind::Code, &text[start..i]));
                }
                out.push((kind, &text[i..end]));
                start = end;
                i = end;
            },
            None => i += 1,
        }
    }
    if start < bytes.len() {
        out.push((Kind::Code, &text[start..]));
    }
    out
}

/// Whether the attribute that starts `rest` gates its item to tests. The
/// whole attribute is read, whitespace removed, as rustfmt may split it
/// over lines.
fn is_test_attribute(rest: &str) -> bool {
    let rest = rest.trim_start();
    if !rest.starts_with("#[cfg(") {
        return false;
    }
    let attribute = squeeze(&rest[..rest.find(']').map_or(rest.len(), |end| end + 1)]);
    attribute.starts_with("#[cfg(test)]") || attribute.starts_with("#[cfg(all(test,")
}

/// An attributed field starts with its name and type/value separator.
fn starts_field(mut item: &str) -> bool {
    item = item.trim_start();
    while let Some(attribute) = item.strip_prefix("#[") {
        let Some((_, rest)) = attribute.split_once(']') else {
            return false;
        };
        item = rest.trim_start();
    }
    let length = item.bytes().take_while(|b| is_ident(*b)).count();
    let rest = item[length..].trim_start();
    length > 0 && rest.starts_with(':') && !rest.starts_with("::")
}

/// Byte offset past the item: its terminator, closing brace or field comma.
fn item_end(code: &str, start: usize) -> usize {
    let field = starts_field(&code[start..]);
    let (mut braces, mut groups, mut angles, mut at) = (0i32, 0i32, 0i32, start);
    for (kind, part) in segments(&code[start..]) {
        if kind == Kind::Code {
            for (offset, c) in part.char_indices() {
                match c {
                    '(' | '[' => groups += 1,
                    ')' | ']' => groups -= 1,
                    '<' if field && groups == 0 => angles += 1,
                    '>' if field && groups == 0 && angles > 0 => angles -= 1,
                    ',' if field && braces == 0 && groups == 0 && angles == 0 => {
                        return at + offset + 1;
                    },
                    '{' => braces += 1,
                    '}' if field && braces == 0 && groups == 0 => return at + offset,
                    '}' => {
                        braces -= 1;
                        if braces == 0 && groups == 0 {
                            let end = at + offset + 1;
                            let rest = &code[end..];
                            let trimmed = rest.trim_start();
                            return if trimmed.starts_with(';') {
                                end + rest.len() - trimmed.len() + 1
                            } else {
                                end
                            };
                        }
                    },
                    ';' if braces == 0 && groups == 0 => return at + offset + 1,
                    _ => {},
                }
            }
        }
        at += part.len();
    }
    code.len()
}

/// Production code: comments and `#[cfg(test)]` items removed.
fn production(text: &str) -> String {
    let code: String = segments(text)
        .into_iter()
        .map(|(kind, part)| match kind {
            Kind::Comment => "\n".repeat(part.matches('\n').count()),
            _ => part.to_string(),
        })
        .collect();
    let mut out = String::new();
    let (mut cursor, mut offset) = (0, 0);
    for line in code.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        if start >= cursor && is_test_attribute(&code[start..]) {
            out.push_str(&code[cursor..start]);
            cursor = item_end(&code, start);
        }
    }
    out.push_str(&code[cursor.min(code.len())..]);
    out
}

fn src() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn module_declaration(line: &str) -> Option<&str> {
    let mut decl = line.trim();
    for visibility in ["pub(crate) ", "pub(super) ", "pub "] {
        decl = decl.strip_prefix(visibility).unwrap_or(decl);
    }
    let name = decl.strip_prefix("mod ")?.strip_suffix(';')?.trim();
    name.bytes().all(is_ident).then_some(name)
}

#[derive(Clone)]
struct Source {
    file: String,
    text: String,
}

/// Every production file, reached from the crate roots through the `mod`
/// declarations and `include!`s that survive [`production`].
fn production_sources() -> Vec<Source> {
    let root = src();
    let mut queue = vec![
        (root.join("lib.rs"), root.clone()),
        (root.join("main.rs"), root.clone()),
    ];
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    while let Some((file, module_dir)) = queue.pop() {
        if !seen.insert(file.clone()) {
            continue;
        }
        let raw = fs::read_to_string(&file).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
        let text = production(&raw);
        let here = file.parent().unwrap().to_path_buf();
        let mut path_attribute = None;
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some(path) =
                trimmed.strip_prefix("#[path = \"").and_then(|r| r.strip_suffix("\"]"))
            {
                path_attribute = Some(path.to_string());
                continue;
            }
            if trimmed.starts_with("#[") {
                continue;
            }
            if let Some(name) = module_declaration(trimmed) {
                let target = match path_attribute.take() {
                    Some(path) => here.join(path),
                    None => {
                        let flat = module_dir.join(format!("{name}.rs"));
                        if flat.exists() {
                            flat
                        } else {
                            module_dir.join(name).join("mod.rs")
                        }
                    },
                };
                assert!(
                    target.exists(),
                    "{} declares module `{name}` at {}, which does not exist",
                    file.display(),
                    target.display()
                );
                let child_dir = if target.ends_with("mod.rs") {
                    target.parent().unwrap().to_path_buf()
                } else {
                    target.with_extension("")
                };
                queue.push((target, child_dir));
            }
            path_attribute = None;
            for (at, _) in trimmed.match_indices("include!(\"") {
                let rest = &trimmed[at + "include!(\"".len()..];
                let included = here.join(&rest[..rest.find('"').unwrap()]);
                assert!(included.exists(), "{} includes {}", file.display(), included.display());
                queue.push((included, module_dir.clone()));
            }
            // A text that production code embeds with `include_str!` (its SQL)
            // is one string literal of that code: its bound mentions count.
            for (at, _) in trimmed.match_indices("include_str!(\"") {
                let rest = &trimmed[at + "include_str!(\"".len()..];
                let included = here.join(&rest[..rest.find('"').unwrap()]);
                assert!(included.exists(), "{} embeds {}", file.display(), included.display());
                let body = fs::read_to_string(&included)
                    .unwrap_or_else(|e| panic!("{}: {e}", included.display()));
                assert!(!body.contains("\"####"), "{} closes the literal", included.display());
                if seen.insert(included.clone()) {
                    out.push(Source {
                        file: included.strip_prefix(&root).unwrap().to_string_lossy().to_string(),
                        text: format!("r####\"{body}\"####"),
                    });
                }
            }
        }
        out.push(Source {
            file: file.strip_prefix(&root).unwrap().to_string_lossy().to_string(),
            text,
        });
    }
    out
}

/// A `fn` or `impl` item of production code, with its byte span.
#[derive(Debug)]
struct Item {
    is_impl: bool,
    name: String,
    span: std::ops::Range<usize>,
}

/// Whether the keyword at `start` begins an item: only item qualifiers stand
/// between it and the end of the previous item, a block opening or an
/// attribute. `fn` and `impl` in type position (`fn(u8)`, `-> impl Fn`) do
/// not.
fn starts_item(code: &str, start: usize) -> bool {
    let mut before = code[..start].trim_end();
    loop {
        if before.ends_with(')') {
            if let Some(visibility) = before.rfind("pub(") {
                if before[visibility..].find(')') == Some(before.len() - visibility - 1) {
                    before = before[..visibility].trim_end();
                    continue;
                }
            }
        }
        let word_start = before
            .rfind(|c: char| c.is_whitespace() || matches!(c, ';' | '{' | '}' | ']'))
            .map_or(0, |i| i + 1);
        if ["pub", "async", "const", "unsafe", "default", "extern"].contains(&&before[word_start..])
        {
            before = before[..word_start].trim_end();
            continue;
        }
        break;
    }
    before.is_empty() || before.ends_with([';', '{', '}', ']'])
}

fn leading_ident(text: &str) -> Option<String> {
    let name: String =
        text.trim_start().bytes().take_while(|b| is_ident(*b)).map(char::from).collect();
    (!name.is_empty()).then_some(name)
}

/// The self type an `impl` header names: `impl<T> Trait for Type<T>` gives
/// `Type`.
fn impl_type(header: &str) -> Option<String> {
    let mut header = header.trim_start();
    if header.starts_with('<') {
        let mut depth = 0;
        let close = header.char_indices().find_map(|(i, c)| {
            depth += match c {
                '<' => 1,
                '>' => -1,
                _ => 0,
            };
            (depth == 0).then_some(i)
        })?;
        header = &header[close + 1..];
    }
    let header = header.split(['{', ';']).next()?;
    let ty = header.rsplit(" for ").next()?.trim().trim_start_matches('&');
    let path = ty.split(['<', ' ', '\n']).next()?;
    leading_ident(path.rsplit("::").next()?)
}

/// The `fn` and `impl` items of production `code`.
fn items(code: &str) -> Vec<Item> {
    let bytes = code.as_bytes();
    let mut out = Vec::new();
    let mut at = 0;
    for (kind, part) in segments(code) {
        if kind == Kind::Code {
            for keyword in ["fn", "impl"] {
                for (offset, _) in part.match_indices(keyword) {
                    let start = at + offset;
                    let end = start + keyword.len();
                    if (start > 0 && is_ident(bytes[start - 1]))
                        || bytes.get(end).is_some_and(|b| is_ident(*b))
                        || !starts_item(code, start)
                    {
                        continue;
                    }
                    let name = if keyword == "fn" {
                        leading_ident(&code[end..])
                    } else {
                        impl_type(&code[end..])
                    };
                    if let Some(name) = name {
                        out.push(Item {
                            is_impl: keyword == "impl",
                            name,
                            span: start..item_end(code, start),
                        });
                    }
                }
            }
        }
        at += part.len();
    }
    out
}

/// The innermost `impl` (empty outside one) and `fn` (`<module>` outside one)
/// whose span contains byte `at`.
fn owner(items: &[Item], at: usize) -> (String, String) {
    let innermost = |is_impl: bool| {
        items
            .iter()
            .filter(|item| item.is_impl == is_impl && item.span.contains(&at))
            .min_by_key(|item| item.span.len())
            .map(|item| item.name.clone())
    };
    (
        innermost(true).unwrap_or_default(),
        innermost(false).unwrap_or_else(|| "<module>".into()),
    )
}

const CONSTRUCTORS: [&str; 9] = [
    "PgPool::connect",
    "Pool::<Postgres>::connect",
    "PgPoolOptions::new()",
    "PgConnection::connect",
    "PgListener::connect",
    ".connect_with(",
    ".connect_lazy(",
    ".connect_lazy_with(",
    ".connect()",
];

/// Every pool or connection constructor in production `code`, with its owner.
fn constructors(code: &str) -> Vec<(String, String, &'static str)> {
    if !CONSTRUCTORS.iter().any(|needle| code.contains(needle)) {
        return Vec::new();
    }
    let items = items(code);
    let mut found = Vec::new();
    for needle in CONSTRUCTORS {
        for (at, _) in code.match_indices(needle) {
            let (ty, function) = owner(&items, at);
            found.push((ty, function, needle));
        }
    }
    found
}

const GUCS: [&str; 3] = [
    "lock_timeout",
    "statement_timeout",
    "idle_in_transaction_session_timeout",
];

/// The text in lower case, without whitespace, quotes or backslashes.
fn folded(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '\'' | '"' | '\\'))
        .flat_map(char::to_lowercase)
        .collect()
}

/// Every mention of a bound's name in a string literal of production `code`,
/// with what the text before it does with it: a read, a change (and which
/// kind), the bare name (an options key or a constant), or anything else.
fn bound_mentions(code: &str) -> Vec<String> {
    let mut mentions = Vec::new();
    for (kind, literal) in segments(code) {
        if kind != Kind::Literal {
            continue;
        }
        // The literal's text, between its quotes (`"…"`, `b"…"`, `r#"…"#`).
        let open = literal.find('"').map_or(1, |i| i + 1);
        let literal = &literal[open..literal.rfind('"').unwrap_or(literal.len()).max(open)];
        // PostgreSQL folds unquoted names to lower case: `SET STATEMENT_TIMEOUT`
        // is the same setting. ASCII folding keeps every byte offset.
        let literal = literal.to_ascii_lowercase();
        let literal = literal.as_str();
        let bytes = literal.as_bytes();
        for guc in GUCS {
            for (at, _) in literal.match_indices(guc) {
                let end = at + guc.len();
                if (at > 0 && is_ident(bytes[at - 1]))
                    || bytes.get(end).is_some_and(|b| is_ident(*b))
                {
                    continue;
                }
                let before = folded(&literal[..at]);
                let after = folded(&literal[end..]);
                let how = if before.ends_with("current_setting(") || before.ends_with("show") {
                    "read"
                } else if before.ends_with("set_config(") {
                    match after.split(')').next().and_then(|args| args.rsplit(',').next()) {
                        Some("true") => "set_config local",
                        Some("false") => "set_config session",
                        _ => "set_config unknown",
                    }
                } else if before.ends_with("reset") {
                    "RESET"
                } else if before.ends_with("setlocal") {
                    "SET LOCAL"
                } else if before.ends_with("setsession") {
                    "SET SESSION"
                } else if before.ends_with("set") {
                    "SET"
                } else if before.ends_with("-c") || before.ends_with("-c%20") {
                    "-c option"
                } else if before.is_empty() && after.is_empty() {
                    "name"
                } else {
                    "other"
                };
                mentions.push(format!("{how} {guc}"));
            }
        }
    }
    mentions.sort();
    mentions
}

#[test]
fn the_guard_sees_what_it_guards() {
    let code = production(
        "impl Other {\n    pub fn new() -> Self { Self }\n}\n\
         impl<T: Clone> JournalBackend for PgJournalBackend<T> {\n\
         \x20   fn helper() {}\n\
         \x20   pub(crate) async fn new(pool: &PgPool) -> Self {\n\
         \x20       let p = PgPoolOptions::new();\n        Self\n    }\n\
         \x20   fn after() { let q = PgPoolOptions::new(); }\n}\n\
         fn takes(f: fn(u8) -> u8, g: impl Fn()) -> impl Fn() { PgPoolOptions::new(); }\n\
         static POOL: () = { PgPoolOptions::new(); };\n",
    );
    let owners: Vec<_> = constructors(&code)
        .into_iter()
        .map(|(ty, function, _)| format!("{ty}::{function}"))
        .collect();
    assert_eq!(owners, [
        "PgJournalBackend::new",
        "PgJournalBackend::after",
        "::takes",
        "::<module>"
    ]);
    let mentions = bound_mentions(&production(
        "q(\"SELECT set_config( 'statement_timeout', '0', false)\");\n\
         q(\"SELECT set_config('lock_timeout', $1, true)\");\n\
         q(\"RESET lock_timeout\"); q(\"SET  LOCAL lock_timeout = '1s'\");\n\
         q(\"set Session statement_timeout = 0\"); q(\"set idle_in_transaction_session_timeout = 0\");\n\
         o([(\"lock_timeout\", \"0\")]); o(\"-c statement_timeout=0\");\n\
         q(\"SELECT current_setting('lock_timeout')\"); q(\"SHOW lock_timeout\");\n\
         m(\"expected lock_timeout={}\"); let lock_timeout_ms = 1; // statement_timeout\n\
         q(\"SET STATEMENT_TIMEOUT = 0\"); q(\"Reset Lock_Timeout\");\n",
    ));
    assert_eq!(mentions, [
        "-c option statement_timeout",
        "RESET lock_timeout",
        "RESET lock_timeout",
        "SET LOCAL lock_timeout",
        "SET SESSION statement_timeout",
        "SET idle_in_transaction_session_timeout",
        "SET statement_timeout",
        "name lock_timeout",
        "other lock_timeout",
        "read lock_timeout",
        "read lock_timeout",
        "set_config local lock_timeout",
        "set_config session statement_timeout",
    ]);
}

/// The production body of the function whose signature starts with `signature`.
fn function(text: &str, signature: &str) -> String {
    let start = text.find(signature).unwrap_or_else(|| panic!("`{signature}` not found"));
    text[start..item_end(text, start)].to_string()
}

fn squeeze(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

fn source(file: &str) -> String {
    production_sources()
        .into_iter()
        .find(|s| s.file == file)
        .unwrap_or_else(|| panic!("{file} is not production code"))
        .text
}

#[test]
fn the_guard_reads_production_code_only() {
    let fields = production(
        "struct Example {
    #[cfg(all(test, feature = \"postgres\"))]
             removed: Option<Result<(u8, u8), ()>>,
    kept: u8,
}
         impl Example {
fn build() -> Self { Self {
         #[cfg(test)]
removed: None,
kept: 0,
} }
}
",
    );
    assert!(!fields.contains("removed"));
    assert!(fields.contains("kept: u8") && fields.contains("kept: 0"));
    assert!(fields.contains("fn build"));

    let text = production(
        "fn kept() { let s = \"} // {\"; let c = '{'; }\n\
         // PgPool::connect in a comment\n\
         /* PgPool::connect /* nested */ */\n\
         #[cfg(test)]\n\
         mod tests {\n    fn gone() { let s = r#\"}\"#; }\n}\n\
         #[cfg(all(test, feature = \"postgres\"))]\n\
         use gone::Thing;\n\
         #[cfg(all(\n    test,\n    target_os = \"linux\"\n))]\n\
         mod gone_too;\n\
         fn also_kept<'a>(x: &'a str) {}\n",
    );
    assert!(text.contains("fn kept()") && text.contains("fn also_kept"), "{text}");
    assert!(!text.contains("PgPool") && !text.contains("gone"), "{text}");
    let files: BTreeSet<String> = production_sources().into_iter().map(|s| s.file).collect();
    for file in [
        "main.rs",
        "lib.rs",
        "db.rs",
        "db_session.rs",
        "daemon.rs",
        "api.rs",
    ] {
        assert!(files.contains(file), "{file} missing from {files:?}");
    }
    let test_only = files.iter().filter(|f| f.contains("test") || f.ends_with("worker_venue.rs"));
    assert_eq!(test_only.count(), 0, "test-only files read as production: {files:?}");
}

#[test]
fn every_daemon_pool_and_connection_is_built_where_the_bounds_reach_it() {
    // `connect_daemon_pool` delegates to `connect_daemon_pool_with`, as
    // `BudgetBasisAlarm::new` delegates to `with_metrics`.
    let allowed: BTreeSet<(&str, &str, &str)> = [
        ("db_session.rs", "", "connect_daemon_pool_with"),
        ("order_journal_store.rs", "PgJournalBackend", "new"),
        ("budget_basis_alarm.rs", "BudgetBasisAlarm", "with_metrics"),
        ("db.rs", "", "run_db_command"),
        // Package 2's dormant Spot owner opens raw connections from the
        // daemon pool's connect options, so a balance daemon's bounds are
        // inherited, and appends its own stricter reviewed limits:
        // the clock store (300 ms lock, 1 s statement, 1 s idle at startup),
        ("venue_clock_store.rs", "ClockSampleStore", "initialize"),
        // the budget bootstrap (1 s statement and idle at startup, 300 ms
        // lock as its first statement, sql/settings.sql),
        ("venue_budget/bootstrap.rs", "", "observe_bootstrap"),
        // and the pause restoration (300 ms lock, 1 s statement, 1 s idle at
        // startup).
        ("venue_budget/restore.rs", "", "existing_pause"),
        // PS-2a's non-trading budget bootstrap (composed only by PS-6's
        // non-trading start, which `main` does not build): one raw connection from the
        // pool's options with 300 ms lock, 1 s statement and 1 s idle at
        // startup, then sql/settings.sql checked; 5 s overall with the
        // restoration.
        ("venue_budget/bootstrap.rs", "", "observe_non_trading"),
        // 8m-4's bounded apply owns a single raw socket and inherits the
        // daemon's startup limits before BEGIN and the transaction's bounds.
        ("cutover_tx/tx2.rs", "", "apply_tx"),
        // PS-2b's pause keeper write (spawned only by PS-3's non-trading
        // TIME owner, built only by PS-6's non-trading start): one
        // raw connection at a time from the pool's options with 300 ms lock,
        // 1 s statement and 1 s idle at startup, sql/settings.sql checked,
        // 2 s per write; its lost-ACK confirmation opens one fresh one alike.
        ("venue_budget/pause_store.rs", "", "persist"),
        // Package 3's dormant Spot owners (no production caller) do the
        // same, so the bounds of the pool they are given are inherited:
        // the N5 claim store (1 s statement and idle at startup, then
        // sql/settings.sql as its first statement: 300 ms lock),
        ("venue_budget/n5_claim/mod.rs", "", "raw_connection"),
        // the cold source-audit page reader (read-only, 1 s statement and
        // idle at startup; its lock bound is the inherited one),
        ("venue_budget/source_audit.rs", "", "observe"),
        // and the cold source-audit run (1 s statement and idle at startup,
        // then sql/settings.sql: 300 ms lock).
        ("venue_budget/source_audit/run.rs", "", "begin"),
        // 8k-2's dormant pre reader (no production caller, checked by
        // package5a_owners_stay_dormant_or_bounded): one read-only
        // autocommit statement on one fresh connection from the connect
        // options its caller passes, under the caller's deadline, closed
        // before it returns; its caller (8k-1's transport) passes the daemon
        // pool's, as package 2's and 3's owners take theirs. Since 8k-3a it
        // is `fetch`, the one owner of 8k-2's pre statement and of the
        // non-trading scope's pre and post statement (PLAN-r2 §6.1).
        ("balance_reconciliation/snapshot.rs", "", "fetch"),
    ]
    .into_iter()
    .collect();
    let mut found = Vec::new();
    for source in production_sources() {
        for (ty, function, needle) in constructors(&source.text) {
            found.push((source.file.clone(), ty, function, needle));
        }
    }
    let stray: Vec<_> = found
        .iter()
        .filter(|(file, ty, function, _)| {
            !allowed.contains(&(file.as_str(), ty.as_str(), function.as_str()))
        })
        .collect();
    assert!(
        stray.is_empty(),
        "pool or connection built outside the bounded owners: {stray:?}"
    );
    let owners: BTreeSet<(&str, &str, &str)> = found
        .iter()
        .map(|(file, ty, function, _)| (file.as_str(), ty.as_str(), function.as_str()))
        .collect();
    assert_eq!(owners, allowed, "every allowed owner still builds its pool");
}

#[test]
fn every_mention_of_a_session_bound_is_a_known_one() {
    let each = |how: &str| GUCS.iter().map(|guc| format!("{how} {guc}")).collect::<Vec<_>>();
    // Package 3 embeds package 2's sql/settings.sql twice more.
    let settings_sql = || {
        [each("set_config local"), vec![
            "other lock_timeout".to_string(),
            "other statement_timeout".to_string(),
        ]]
        .concat()
    };
    let mut expected: BTreeMap<String, Vec<String>> = [
        // The three Startup options, the self-check's read and its message.
        ("db_session.rs", [each("name"), each("read"), each("other")].concat()),
        // The existing transaction-local bounds, and 8l-7b's authorization
        // transaction's own (lock 200 ms, statement 500 ms, idle 1 s).
        ("order_journal_balance.rs", {
            let mut both = [each("set_config local"), each("set_config local")].concat();
            both.sort();
            both
        }),
        ("order_journal_readiness.rs", each("set_config local")),
        ("venue_ledger_store.rs", each("set_config local")),
        // ADR-0056 step 8l-4: the ledger's bounds, first in the balance
        // suspension clear's transaction.
        ("balance_accounting.rs", each("set_config local")),
        // The alarm's own session statement bound.
        ("budget_basis_alarm.rs", vec!["SET statement_timeout".to_string()]),
        // Package 2's clock store: its three Startup options, and the
        // session statement that confirms them on each new connection.
        ("venue_clock_store.rs", [each("name"), each("set_config session")].concat()),
        // Package 2's budget bootstrap: its two Startup options, and the
        // names it checks in the settings row its first statement returns;
        // PS-2a's non-trading bootstrap: its three Startup options (it
        // checks the same settings row).
        (
            "venue_budget/bootstrap.rs",
            [
                vec![
                    "name idle_in_transaction_session_timeout".to_string(),
                    "name lock_timeout".to_string(),
                    "name statement_timeout".to_string(),
                    "name statement_timeout".to_string(),
                ],
                each("name"),
            ]
            .concat(),
        ),
        // That first statement: transaction-local, like the journal's and
        // the ledger's; two of its result columns are named after a bound.
        (
            "venue_budget/sql/settings.sql",
            [each("set_config local"), vec![
                "other lock_timeout".to_string(),
                "other statement_timeout".to_string(),
            ]]
            .concat(),
        ),
        // Package 2's pause restoration: its three Startup options.
        ("venue_budget/restore.rs", each("name")),
        // PS-2b's pause keeper write: its three Startup options.
        ("venue_budget/pause_store.rs", each("name")),
        // Package 3's cold snapshot: transaction-local limits (20 ms lock,
        // 40 ms statement, 1 s idle) set after BEGIN on a connection of the
        // pool it is given, so the inherited bounds cover BEGIN itself.
        ("spot_order_set_store/cold_audit.rs", each("set_config local")),
        // Package 3's N5 claim store: its two Startup options, and the
        // names it checks in the settings row its first statement returns.
        ("venue_budget/n5_claim/mod.rs", vec![
            "name idle_in_transaction_session_timeout".to_string(),
            "name lock_timeout".to_string(),
            "name statement_timeout".to_string(),
            "name statement_timeout".to_string(),
        ]),
        // Package 3's cold source-audit page reader: its two Startup options.
        ("venue_budget/source_audit.rs", vec![
            "name idle_in_transaction_session_timeout".to_string(),
            "name statement_timeout".to_string(),
        ]),
        // Package 3's cold source-audit run: like the N5 claim store.
        ("venue_budget/source_audit/run.rs", vec![
            "name idle_in_transaction_session_timeout".to_string(),
            "name lock_timeout".to_string(),
            "name statement_timeout".to_string(),
            "name statement_timeout".to_string(),
        ]),
        // The same sql/settings.sql, embedded by the N5 claim store and by
        // the source-audit run: the guard names each by the path it is
        // reached through.
        ("venue_budget/n5_claim/../sql/settings.sql", settings_sql()),
        ("venue_budget/source_audit/../sql/settings.sql", settings_sql()),
        // Completion sets its reviewed 2 s / 5 s / 5 s bounds immediately
        // after BEGIN, before the one exclusive certificate lock.
        ("cutover_tx/tx2/completion.rs", each("set_config local")),
    ]
    .into_iter()
    .map(|(file, mentions)| (file.to_string(), mentions))
    .collect();
    for mentions in expected.values_mut() {
        mentions.sort();
    }
    let observed: BTreeMap<String, Vec<String>> = production_sources()
        .into_iter()
        .map(|s| (s.file, bound_mentions(&s.text)))
        .filter(|(_, mentions)| !mentions.is_empty())
        .collect();
    assert_eq!(observed, expected, "a session bound is read or changed outside the known sites");
}

#[test]
fn main_wires_the_account_kind_and_checks_the_bounds_before_schema_readiness() {
    let main = source("main.rs");
    assert!(
        squeeze(&main)
            .contains("connect_database(database_url,parts.venue.capabilities().account_kind)"),
        "main must pass the venue's account kind"
    );
    let connect = squeeze(&function(&main, "async fn connect_database("));
    assert!(
        connect.contains(
            "connect_database_with(database_url,account_kind,SessionBounds::BALANCE,SessionBounds::BALANCE,)"
        ),
        "production applies and expects the same bounds: {connect}"
    );
    let body = squeeze(&function(&main, "async fn connect_database_with("));
    assert!(
        body.contains("db_session::connect_daemon_pool_with(database_url,account_kind,applied)"),
        "the retry loop builds the pool through db_session"
    );
    let check = body
        .find(
            "ifaccount_kind==AccountKind::BalanceAccount{ifletErr(error)=db_session::verify_session_bounds(&pool,expected).await{",
        )
        .expect("a balance account runs the self-check");
    let readiness = body
        .find("db::verify_adr0052_schema_readiness(&pool)")
        .expect("schema readiness still runs");
    assert!(check < readiness, "the self-check runs before schema readiness");
}

#[test]
fn a_position_account_pool_is_exactly_the_original_connect() {
    let body = function(&source("db_session.rs"), "pub async fn connect_daemon_pool_with(");
    assert!(
        body.contains("AccountKind::PositionAccount => sqlx::PgPool::connect(database_url).await,"),
        "the position-account branch must stay sqlx::PgPool::connect(database_url): {body}"
    );
    assert_eq!(
        body.matches("PositionAccount").count(),
        1,
        "one position-account branch: {body}"
    );
}

/// Package 3's dormant connection owners build from the connect options of
/// the pool they are given, so a balance daemon's bounds are inherited, and
/// append stricter Startup options. One of them, the N5 cold read, lives in
/// robson-store, outside the robsond sources the other checks read; robsond's
/// N5 claim store passes it its pool. Its only connection and bound names are
/// checked here.
#[test]
fn package3_connection_owners_inherit_the_pool_bounds() {
    let stricter = r#".clone().options([("statement_timeout","1s"),("idle_in_transaction_session_timeout","1s"),])"#;
    let n5 =
        squeeze(&function(&source("venue_budget/n5_claim/mod.rs"), "async fn raw_connection("));
    assert!(n5.contains(&format!("letoptions=(*pool.connect_options()){stricter};")), "{n5}");
    let run = source("venue_budget/source_audit/run.rs");
    let options = squeeze(&function(&run, "fn options(pool: &PgPool)"));
    assert!(options.contains(&format!("(*pool.connect_options()){stricter}")), "{options}");
    assert!(squeeze(&function(&run, "async fn begin(")).contains("options(pool).connect()"));
    let observe = squeeze(&function(&source("venue_budget/source_audit.rs"), "async fn observe("));
    assert!(
        observe.contains(
            r#"letoptions=(*pool.connect_options()).clone().options([("default_transaction_read_only","on"),("statement_timeout","1s"),("idle_in_transaction_session_timeout","1s"),]);"#
        ),
        "{observe}"
    );

    let store = Path::new(env!("CARGO_MANIFEST_DIR")).join("../robson-store/src/native_n5.rs");
    let code = production(&fs::read_to_string(store).unwrap());
    let built: Vec<String> = constructors(&code)
        .into_iter()
        .map(|(ty, function, needle)| format!("{ty}::{function} {needle}"))
        .collect();
    assert_eq!(built, ["::read .connect()"]);
    let read = squeeze(&function(&code, "pub async fn read("));
    assert!(
        read.contains(&format!("letoptions=(*pool.connect_options()){stricter};")),
        "{read}"
    );
    assert_eq!(bound_mentions(&code), [
        "name idle_in_transaction_session_timeout",
        "name statement_timeout"
    ]);
}

/// Package 3's cold installer and the cold owner's capture, with the rows it
/// retains, run only in tests: neither is production code. Production keeps
/// the owner's anchor read, which the cold snapshot uses.
#[test]
fn package3_test_only_owners_stay_out_of_production() {
    let files: BTreeSet<String> = production_sources().into_iter().map(|s| s.file).collect();
    assert!(
        !files.iter().any(|file| file.starts_with("spot_order_set_store/cold_install")),
        "the cold installer is production code: {files:?}"
    );
    let owner = source("spot_order_set_store/cold_owner.rs");
    assert!(owner.contains("pub(super) async fn read_anchor("), "{owner}");
    for test_only in [
        "fn capture(",
        "ColdOwnerCut",
        "CapturedRows",
        "impl ColdSourceSink",
    ] {
        assert!(!owner.contains(test_only), "{test_only} is production code");
    }
}

/// Package 4's supervised startup is the only producer of the Spot writer a
/// daemon can serve on, and it runs only in tests, like the cold installer
/// and the cold owner's capture it drives. Production compiles the handoff
/// type and the daemon's private assembly that would consume one, but no
/// code that constructs a handoff or builds a daemon from it, and neither
/// the supervised preflight (with its own loopback pool) nor its command.
#[test]
fn package4_supervised_startup_stays_out_of_production() {
    let sources = production_sources();
    let files: BTreeSet<&str> = sources.iter().map(|s| s.file.as_str()).collect();
    assert!(
        !files.contains("spot_supervised_preflight.rs"),
        "the supervised preflight is production code: {files:?}"
    );
    let startup = source("spot_order_set_store/spot_startup.rs");
    assert!(startup.contains("pub(crate) struct SpotReady {"), "{startup}");
    for test_only in [
        "trait SpotSupervisor",
        "fn record_epoch",
        "fn capture",
        "fn install",
        "fn audit_source_for_preflight",
        "fn admit",
        "fn authenticate",
        "INSTALLER",
    ] {
        assert!(!startup.contains(test_only), "{test_only} is production code");
    }
    // Besides its definition and its accessors' impl, no production
    // `SpotReady {` exists: nothing builds one.
    let built: Vec<(&str, usize)> = sources
        .iter()
        .map(|s| {
            let named = s.text.matches("SpotReady {").count();
            let declared = s.text.matches("struct SpotReady {").count()
                + s.text.matches("impl SpotReady {").count();
            (s.file.as_str(), named - declared)
        })
        .filter(|(_, count)| *count > 0)
        .collect();
    assert!(built.is_empty(), "a production SpotReady is built: {built:?}");
    assert_eq!(startup.matches("impl SpotReady {").count(), 1, "{startup}");
    assert!(!source("daemon.rs").contains("fn with_supervised_spot("));
    let main = source("main.rs");
    assert!(
        !main.contains("spot_supervised_preflight") && !main.contains("spot-supervised-preflight"),
        "{main}"
    );
    assert!(!source("venue_budget/source_audit.rs").contains("fn describe_existing_source("));
    assert!(!source("venue_budget/source_audit/run.rs").contains("fn start_existing("));
}

/// Package 5a's owners on a balance daemon, one line each: what 8k-1 B,
/// 8k-2, 8k-3a..3c, 8l-1, 8l-2, 8l-3a/3b, 8l-4a, 8l-4b, 8l-5a/5b, 8p-1,
/// 8p-2, 8p-4, 8p-O, 8m-1 and 8m-3 (and the composition's binding of 8p-4's
/// mark venue) add to its database paths, and that each dormant one keeps no
/// production caller. Its one connection owner is allowed above, with its
/// reason; its one bound site is known above. Each set is the union of the
/// lanes' own on the composed tree (the PS lanes' owners have their own test
/// below).
#[test]
fn package5a_owners_stay_dormant_or_bounded() {
    let sources = production_sources();
    let naming = |needle: &str| -> BTreeSet<String> {
        sources
            .iter()
            .filter(|s| s.text.contains(needle))
            .map(|s| s.file.clone())
            .collect()
    };
    let outside = |needle: &str, owner: &str| -> BTreeSet<String> {
        naming(needle).into_iter().filter(|file| !file.starts_with(owner)).collect()
    };
    let none = BTreeSet::<String>::new();
    let only = |file: &str| BTreeSet::from([file.to_string()]);
    // 8k-1 B: only 8k-2's dormant detector records the venue_discrepancy
    // fence; the release endpoint's refusal reads the gate and sends no SQL.
    assert_eq!(outside("VenueDiscrepancy", "balance_reconciliation/"), none);
    // 8k-2: the detector is declared and nothing calls it; its pre reader is
    // the connection owner allowed above.
    // 8l-3b's dormant cash writer takes 8k-2's qualified verdict and its
    // interval (`BaseVerdict`, `ObservationInterval`) as its input.
    // 8l-5a's dormant re-anchor runs O1 and O2 through 8k-3a's capture.
    // 8m-5a's dormant cutover observer reuses only the receipt interval.
    let detector_users = BTreeSet::from(
        [
            "cutover_observation.rs",
            "lib.rs",
            "venue_ledger_store/cash/writer.rs",
            "venue_ledger_store/cash/reanchor.rs",
        ]
        .map(String::from),
    );
    assert_eq!(outside("balance_reconciliation", "balance_reconciliation/"), detector_users);
    assert_eq!(source("lib.rs").matches("mod balance_reconciliation;").count(), 1);
    assert_eq!(outside("read_pre", "balance_reconciliation/"), none);
    let completion = "cutover_tx/tx2/completion.rs";
    let completion_writes = "cutover_completion_writes.rs";
    // 8m-6's certificate service adapts its injected evidence to completion's
    // observation port.
    let certificate = "cutover_certificate.rs";
    let observation_users: BTreeSet<_> =
        ["lib.rs", completion, completion_writes, certificate].map(String::from).into();
    assert_eq!(outside("cutover_observation", "cutover_observation"), observation_users);
    // 8m-6: the daemon's non-trading start reads and labels its mode (§6.9
    // step 1); nothing else names the module.
    let mode_users: BTreeSet<String> = ["daemon.rs", "lib.rs", "api.rs"].map(String::from).into();
    assert_eq!(outside("cutover_mode", "cutover_mode"), mode_users);
    // 8l-1: S8-4's tables are migrations only; the production texts that
    // name any of them are 8l-2's read-only barrier statement, 8l-3a's
    // read-only cash statements, record_trades' one write, the
    // unattributed-fill invalidation (PLAN-r4 §6.10), 8l-3b's cash writer
    // (its context read and its checkpoint, discrepancy and sighting writes;
    // PLAN-r4 §6.4), which has no production caller, 8p-4's read-only
    // leg-facts statement, which names dust_ledger only, and 8l-6b's read-only
    // cohort-net statement, which names dust_ledger only and has no
    // production caller (8l-8 composes it), 8l-6d2's valuation statement (the
    // same), and 8l-6c's dust close writer
    // (its read-only context and its one write; PLAN-r4 §6.1), which has no
    // production caller (8j's close path calls it).
    let tables = [
        "cash_anchors",
        "cash_checkpoints",
        "cash_discrepancies",
        "cash_sightings",
        "cash_reanchors",
        "cash_attested_flows",
        "dust_ledger",
        "accounting_invalidations",
    ];
    // 8l-5b's metric robsond_cash_reanchors_total names a table only inside
    // its own name: metrics.rs holds no statement.
    let metrics = source("metrics.rs").replace("robsond_cash_reanchors_total", "");
    assert!(tables.iter().all(|table| !metrics.contains(table)));
    let named: BTreeSet<String> = tables
        .iter()
        .flat_map(|table| naming(table))
        .filter(|file| file != "metrics.rs")
        .collect();
    let cash_sql = [
        "venue_ledger_store/cash/expected.sql",
        "venue_ledger_store/cash/discrepancy.sql",
        "venue_ledger_store/cash/state.sql",
    ];
    let (barrier, trades) = ("venue_ledger_store/settlement.sql", "venue_ledger_store/trades.rs");
    let writer = [
        "venue_ledger_store/cash/context.sql",
        "venue_ledger_store/cash/writer.rs",
    ];
    // 8l-5b's re-anchor: its context read and its one write statement (the
    // anchor, the re-anchor row, its flows, the checkpoint and the
    // discrepancy's closure; PLAN-r4 §6.12), which has no production caller.
    let reanchor_sql = [
        "venue_ledger_store/cash/reanchor/context.sql",
        "venue_ledger_store/cash/reanchor/write.sql",
    ];
    // 8p-4's leg-facts statement, which has no production caller (below).
    let leg_facts_sql = "venue_ledger_store/leg_facts.sql";
    // 8l-6b's cohort-net statement (PLAN-r4 §6.1), which has no production
    // caller.
    let cohort_sql = "venue_ledger_store/trade_accounting.sql";
    // 8k-2's pre statement reads the written-off pool (8l-6d1), read-only,
    // naming dust_ledger only.
    let partition_sql = "balance_reconciliation/btc_partition.sql";
    // 8l-6d2's open-leg valuation and written-off pools, read-only, naming
    // dust_ledger only, with no production caller (8l-8 composes it).
    let valuation_sql = "venue_ledger_store/valuation.sql";
    let dust = [
        "venue_ledger_store/dust/context.sql",
        "venue_ledger_store/dust/write.sql",
    ];
    // 8m-4's tx2b: the cutover anchor's insert (quote, no observation) and
    // its re-read, which has no production caller (8m-6).
    let tx2_rs = "cutover_tx/tx2.rs";
    let expected: BTreeSet<String> = cash_sql
        .iter()
        .chain([
            &barrier,
            &trades,
            &leg_facts_sql,
            &cohort_sql,
            &partition_sql,
            &valuation_sql,
            &tx2_rs,
            &completion,
            &completion_writes,
            &"boundary/boundary_completion_context.sql",
            &"boundary/digest.sql",
        ])
        .chain(&writer)
        .chain(&reanchor_sql)
        .chain(&dust)
        .map(|file| file.to_string())
        .collect();
    assert_eq!(named, expected);
    let tx2_tables: Vec<&str> =
        tables.into_iter().filter(|table| naming(table).contains(tx2_rs)).collect();
    assert_eq!(tx2_tables, ["cash_anchors"]);
    let completion_tables = |owner: &str| {
        tables
            .into_iter()
            .filter(|table| naming(table).contains(owner))
            .collect::<Vec<_>>()
    };
    assert_eq!(completion_tables(completion), ["cash_anchors", "cash_discrepancies"]);
    assert_eq!(completion_tables(completion_writes), [
        "cash_anchors",
        "cash_checkpoints",
        "cash_discrepancies"
    ]);
    for file in cash_sql.iter().chain([
        &barrier,
        &writer[0],
        &reanchor_sql[0],
        &leg_facts_sql,
        &cohort_sql,
        &partition_sql,
        &valuation_sql,
        &dust[0],
    ]) {
        let text = source(file);
        assert!(["INSERT", "UPDATE", "DELETE"].iter().all(|w| !text.contains(w)), "{file}");
    }
    let leg_facts: Vec<&str> = tables
        .into_iter()
        .filter(|table| naming(table).contains(leg_facts_sql))
        .collect();
    assert_eq!(leg_facts, ["dust_ledger"]);
    let cohort: Vec<&str> =
        tables.into_iter().filter(|table| naming(table).contains(cohort_sql)).collect();
    assert_eq!(cohort, ["dust_ledger"]);
    // 8l-8a2: the balance snapshot composes the cohort net, the valuation,
    // the cash state and the barrier in its one REPEATABLE READ read.
    let snapshot = only("balance_snapshot.rs");
    assert_eq!(outside("read_cohort_net", "venue_ledger_store/trade_accounting"), snapshot);
    let dust_tables = |file: &str| {
        tables
            .into_iter()
            .filter(|table| naming(table).contains(file))
            .collect::<Vec<_>>()
    };
    assert_eq!(dust_tables(dust[0]), ["dust_ledger"]);
    assert_eq!(dust_tables(partition_sql), ["dust_ledger"]);
    assert_eq!(dust_tables(valuation_sql), ["dust_ledger"]);
    assert_eq!(outside("read_valuation", "venue_ledger_store/valuation"), snapshot);
    assert_eq!(dust_tables(dust[1]), ["dust_ledger"]);
    assert_eq!(outside("DustWriter", "venue_ledger_store/dust"), none);
    assert_eq!(naming("INSERT INTO accounting_invalidations"), only(trades));
    // 8l-3a: E(t) and the cash predicates run on their caller's connection
    // and have no production caller yet (8l-3b, 8l-8, 8p, 8n).
    let boundary_readers: BTreeSet<String> = [
        "boundary/context.rs",
        "boundary/validity.rs",
        "boundary/first_reset.rs",
        "boundary/publication.rs",
        "balance_snapshot.rs",
    ]
    .map(String::from)
    .into();
    assert_eq!(outside("read_cash_state", "venue_ledger_store/cash"), boundary_readers);
    assert_eq!(outside("CASH_STATE", "venue_ledger_store/cash"), none);
    // 8l-3b: the cash writer is declared; 8k-3c's dormant route is its one
    // caller (8k-3d's task calls the route).
    let route = only("balance_reconciliation/route.rs");
    assert_eq!(outside("CashWriter", "venue_ledger_store/cash"), route);
    assert_eq!(naming(".conclude("), route);
    assert_eq!(source("balance_reconciliation/route.rs").matches(".conclude(").count(), 1);
    // 8l-5a: the re-anchor service is built nowhere in production; its
    // endpoint takes it as a router extension, which the 5a composition adds
    // with PS-5b's ACCOUNT reads.
    let reanchor = "venue_ledger_store/cash/reanchor.rs";
    let commit = "venue_ledger_store/cash/reanchor/commit.rs";
    assert_eq!(outside("CashReanchor", "venue_ledger_store/cash"), only("api/cash_reanchor.rs"));
    let service: BTreeSet<String> = [reanchor, commit].map(String::from).into();
    assert_eq!(naming("CashReanchor {"), service);
    // 8p-2 writes pending rows; 8p-5 locks its exact row and writes its
    // revision and carried legs; 8p-8 reads the revision and actual inputs.
    let names = |files: &[&str]| files.iter().map(|file| file.to_string()).collect::<BTreeSet<_>>();
    let context = "boundary/boundary_completion_context.sql";
    let writes = "boundary/completion_writes.rs";
    let boundary_completion = "boundary/completion.rs";
    let validity = "boundary/validity_head.sql";
    let first_reset = "boundary/first_reset.rs";
    let reset_guard = "boundary/first_reset_guard.sql";
    let reset_view = "boundary/first_reset_view.sql";
    // C-3: the publication after the first reset, its view and its guards.
    let publication = "boundary/publication.rs";
    let publication_view = "boundary/publication_view.sql";
    let recal_guard = "boundary/recal_guard.sql";
    let recal_apply_guard = "boundary/recal_apply_guard.sql";
    assert_eq!(
        naming("boundary_snapshots"),
        names(&[
            "boundary.rs",
            context,
            writes,
            validity,
            first_reset,
            reset_guard,
            reset_view,
            publication,
            publication_view,
            recal_guard,
            recal_apply_guard
        ])
    );
    // 8l-8c2: the balance month view reads the certified activation's month.
    assert_eq!(
        naming("activation_bases"),
        names(&[
            "boundary.rs",
            context,
            validity,
            tx2_rs,
            completion,
            completion_writes,
            "position_manager/balance_budget.rs"
        ])
    );
    assert_eq!(
        naming("boundary_snapshot_revisions"),
        names(&[
            context,
            writes,
            validity,
            reset_guard,
            reset_view,
            publication_view,
            recal_guard
        ])
    );
    // 8l-8a2 (D2′): the balance snapshot only counts the month's carried legs.
    assert_eq!(naming("boundary_carried_legs"), names(&[writes, "balance_snapshot.rs"]));
    assert_eq!(naming("boundary_reopenings"), none);
    assert_eq!(naming("write_completion("), names(&[completion, completion_writes]));
    assert_eq!(naming("write_snapshot_completion("), names(&[writes, boundary_completion]));
    assert_eq!(outside("boundary::validity", "boundary/"), none);
    assert_eq!(outside("boundary::context", "boundary/"), none);
    assert!(squeeze(&source(writes)).contains("_key:&Participating"));
    let context_sql = source(context);
    assert!(context_sql.contains("FOR UPDATE OF s"));
    assert!(["INSERT INTO", "UPDATE public.", "DELETE FROM"]
        .iter()
        .all(|x| !context_sql.contains(x)));
    assert_eq!(
        naming("digest.sql"),
        names(&[
            "boundary/validity.rs",
            boundary_completion,
            first_reset,
            publication
        ])
    );
    assert_eq!(outside("boundary::completion", "boundary/"), none);
    let boundary = squeeze(&source("boundary.rs"));
    assert!(boundary.contains("sqlx::query(BOUNDS)"), "{boundary}");
    assert!(!boundary.contains("set_config"), "only the ledger's bounds: {boundary}");
    // 8m-1, 8m-3 and 8m-4: S8-6's runs are read by the cutover report's
    // statement and written only by 8m-4's dormant tx1, tx2 and abandonment
    // (8m-5's completion follows); the report is named only by its module
    // declaration, tx1 and tx2's resume, which have no production caller
    // (8m-6). tx2 is tx1's child module, declared there, and runs on the
    // ledger's bounds: the resume, tx2a, the apply (8m-4 PLAN-r2 split C),
    // tx2b and abandonment.
    let tx2_rs = "cutover_tx/tx2.rs";
    let runs: BTreeSet<String> = [
        "cutover_report.sql",
        "cutover_tx.rs",
        tx2_rs,
        completion,
        completion_writes,
        "cutover_mode.rs",
    ]
    .map(String::from)
    .into();
    assert_eq!(naming("venue_cutover"), runs);
    // 8m-6: the certificate service is the one caller of the report, tx1,
    // tx2, resume, abandonment and completion; it runs no statement of its
    // own: its endpoints take it as a router extension, which only the
    // daemon's cutover-mode composition adds, on the manager's own streams
    // and PS's reads, with the evidence its builder makes. C-1b: the one
    // production evidence (`cutover_evidence.rs`) builds the venue facts
    // through their constructor and implements the certificate's evidence
    // trait; it is checked with the other C-1b amendments below.
    c1b_certificate_fences(&sources).unwrap();
    let tx_users: BTreeSet<String> = ["lib.rs", certificate].map(String::from).into();
    assert_eq!(outside("cutover_tx", "cutover_tx"), tx_users);
    assert_eq!(
        naming("cutover_generation.sql"),
        ["cutover_tx.rs", completion].map(String::from).into()
    );
    assert_eq!(outside("tx1(", "cutover_tx"), only(certificate));
    assert_eq!(outside("continue_run(", "cutover_tx"), only(certificate));
    assert_eq!(outside("tx2::", "cutover_tx"), only(certificate));
    assert_eq!(naming("exclude("), only(completion));
    assert_eq!(outside("write_completion(", "cutover_completion_writes"), only(completion));
    assert_eq!(outside("CompletionInput", "cutover_tx"), only(certificate));
    assert_eq!(outside("CutoverCertificate", "cutover_certificate"), {
        ["api/cutover.rs", "daemon.rs", "stop.rs"].map(String::from).into()
    });
    assert_eq!(naming("CutoverCertificate {"), only(certificate));
    let service = squeeze(&source(certificate));
    assert!(!service.contains("sqlx::query"), "the service sends no statement of its own");
    let tx1 = squeeze(&source("cutover_tx.rs"));
    assert!(tx1.contains("sqlx::query(BOUNDS)"), "{tx1}");
    assert_eq!(tx1.matches(".begin_with(").count(), 1, "{tx1}");
    assert_eq!(tx1.matches("pub(crate)modtx2;").count(), 1, "{tx1}");
    let tx2 = squeeze(&source(tx2_rs));
    assert_eq!(tx2.matches("sqlx::query(BOUNDS)").count(), 5, "{tx2}");
    assert!(!tx2.contains("set_config"), "only the ledger's bounds: {tx2}");
    // 8l-2: the barrier runs on its caller's connection, and neither it nor
    // the gate's invalidity marks has a production caller yet (8l-3, 8l-7,
    // 8l-8, 8n).
    assert_eq!(
        outside("read_settlement", "venue_ledger_store/settlement.rs"),
        names(&[
            "boundary/context.rs",
            "boundary/validity.rs",
            "balance_snapshot.rs"
        ])
    );
    // 8l-3b's context read embeds the barrier (one statement, PLAN-r4 §6.4)
    // and its final qualification reads the marks; the writer is dormant.
    // 8k-3a's dormant capture reads them before pre and after post.
    // 8l-5b's re-anchor transaction embeds it too and reads the marks again
    // under the row (PLAN-r4 §6.12).
    let writer_rs = only("venue_ledger_store/cash/writer.rs");
    let barrier_users: BTreeSet<String> =
        writer_rs.iter().cloned().chain([commit.to_string()]).collect();
    assert_eq!(outside("SETTLEMENT_BARRIER", "venue_ledger_store/settlement.rs"), barrier_users);
    let capture = "balance_reconciliation/capture.rs".to_string();
    // C-3a §1.5: the ordinary tick's composition reads them before the
    // completion transaction (its `Attempt`), as completion's callers must.
    let marks = barrier_users
        .iter()
        .cloned()
        .chain([
            capture,
            boundary_completion.to_string(),
            "boundary/tick.rs".to_string(),
        ])
        .collect::<BTreeSet<_>>();
    assert_eq!(naming("invalidity_marks"), marks);
    assert_eq!(naming(".pending_evidence("), none);
    // 8l-4a: its writers run on the journal's and the clear's bounded
    // transactions (balance_accounting.rs, a known bound site above); the
    // generation cell is published in production only by the supervised
    // branch of the daemon's assembly, which needs a SpotReady production
    // never builds (package4_supervised_startup_stays_out_of_production).
    assert_eq!(naming("generation.publish("), only("daemon.rs"));
    let daemon = squeeze(&source("daemon.rs"));
    assert_eq!(daemon.matches("generation.publish(").count(), 1, "{daemon}");
    assert!(daemon.contains("Some(ready)=>{generation.publish(ready.generation().clone());"));
    // 8l-4b: every production projector apply passes the context's step (its
    // bounds first, on the projector's pool): the append path, the stream
    // repair and the projection worker, which takes the manager's context.
    // 8m-4's tx2 (PLAN-r2 split C) applies its recalibration through the
    // projector's keyed entry instead, inside its own bounded transaction on
    // one raw connection: the bounds, the key and its context's conditional
    // bump first, its receipt after. An unfinished socket is dropped raw.
    assert_eq!(naming("apply_event_to_projections("), none);
    let steps: BTreeSet<String> = [
        "event_streams.rs",
        "position_manager.rs",
        "projection_worker.rs",
    ]
    .map(String::from)
    .into();
    assert_eq!(outside("projector_step(", "balance_accounting.rs"), steps);
    // C-3: the boundary recalibration's guarded apply is the second keyed
    // caller, on the connection it acquires itself: the key and its
    // accounting step (refused without the accounting row) first, then the
    // guard, the write, the receipt, the COMMIT.
    let keyed: BTreeSet<String> =
        ["boundary/publication.rs", "cutover_tx/tx2.rs"].map(String::from).into();
    assert_eq!(naming("apply_capital_base_recalibration_participating("), keyed);
    let recal = squeeze(&function(&source("boundary/publication.rs"), "async fn guarded_apply("));
    let recal_at = |needle: &str| recal.find(needle).unwrap_or_else(|| panic!("{needle}: {recal}"));
    let order = [
        recal_at("letmutheld=LedgerConnection::new(pool.acquire().await?);"),
        recal_at("let(muttx,key)=begin(&mutheld).await?;"),
        recal_at(
            "accounting.advance_participating(&muttx,&key).await?\
             .ok_or(AccountingRefusal::NoAccountingRow)?;",
        ),
        recal_at("sqlx::query(APPLY_GUARD)"),
        recal_at("apply_capital_base_recalibration_participating(&muttx,&key,envelope).await?;"),
        recal_at("sqlx::query(RECEIPT)"),
        recal_at("tx.commit()"),
    ];
    assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "{order:?}: {recal}");
    let apply = squeeze(&function(&source("cutover_tx/tx2.rs"), "async fn apply_tx("));
    assert!(
        apply.contains(
            "letmutconnection=PgConnection::connect_with(&ctx.pool.connect_options()).await?;\
             letmuttx=connection\
             .begin().instrument(io(2)).await?;sqlx::query(BOUNDS).execute(&mut*tx).instrument(io(1))\
             .await?;"
        ),
        "{apply}"
    );
    // In order: the key, the conditional bump from v₁, the recalibration on
    // the same transaction, the receipt and COMMIT.
    let at =
        |needle: &str| apply.find(needle).unwrap_or_else(|| panic!("`{needle}` not in {apply}"));
    let order = [
        at("letkey=participate(&muttx).await?;"),
        at("matchaccounting.advance_from(&muttx,&key,run.v1).await{"),
        at("apply_capital_base_recalibration_participating(&muttx,&key,&envelope).await"),
        at("sqlx::query_as(RECEIPT)"),
        at("tx.commit()"),
    ];
    assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "{order:?}: {apply}");
    assert!(
        daemon.contains("letaccounting=self.position_manager.read().await.balance_accounting();")
    );
    // 8p-2's zero reset runs the same step through the projector's
    // owned-connection entry, on a connection it holds as a LedgerConnection,
    // so a late or failed apply retires it raw.
    assert_eq!(naming("apply_month_boundary_reset_on("), only("boundary.rs"));
    assert_eq!(naming("apply_first_boundary_reset_on("), only(first_reset));
    assert_eq!(outside("boundary::first_reset", "boundary/"), none);
    assert!(source(reset_guard).contains("FOR UPDATE OF s"));
    let zero_reset = squeeze(&function(&source("boundary.rs"), "async fn zero_reset("));
    assert!(
        zero_reset.contains(
            "letmutheld=LedgerConnection::new(pool.acquire().await?);letfetch=sqlx::query_as::<_,\
             EventEnvelope>(ENVELOPE).bind(event_id);letenvelope=fetch.fetch_one(held.connection())\
             .instrument(io(1)).await?;failed_seq=Some(envelope.seq);letwritten=\
             apply_month_boundary_reset_on(held.connection(),&envelope,accounting).await?;\
             held.finished=true;"
        ),
        "{zero_reset}"
    );
    // 8p-2: the owner's two callers are the daemon's. Its balance-account
    // poll is routed before the legacy reset (R1), and its startup writes the
    // pending rows first. No production daemon is a balance account yet: the
    // factory refuses Spot and a Spot start needs a supervised handoff.
    // 5a: PS-5b's read owner implements 8p-4's mark venue (its boundary::
    // names are the seam's trait and failure type), and no other production
    // text names the seam. C-3a: the ordinary tick's composition alone calls
    // the mark (c3a_boundary_fences).
    // 8l-8a2: the balance snapshot composes 8p-8's validity facts and its
    // qualification, and reuses the boundary's span and reset id. 8l-8c1:
    // the snapshot's leg-symbol lookup counts under the same span.
    let users: BTreeSet<String> = [
        "daemon.rs",
        "venue_clock_owner/reads.rs",
        "balance_snapshot.rs",
        "position_manager/balance_budget.rs",
    ]
    .map(String::from)
    .into();
    assert_eq!(outside("boundary::", "boundary.rs"), users);
    assert_eq!(outside("MarkVenue", "boundary/"), only("venue_clock_owner/reads.rs"));
    c3a_boundary_fences(&sources).unwrap();
    assert!(daemon.contains(
        "==robson_exec::venue::AccountKind::BalanceAccount{returnself.boundary_tick(now).await;}"
    ));
    let start_up = squeeze(&function(&source("daemon.rs"), "async fn start_up("));
    assert!(
        start_up.contains(
            "->DaemonResult<()>{#[cfg(feature=\"postgres\")]ifletSome((pool,accounting))=self.\
             boundary_owner().await{letpending=crate::boundary::write_pending(&pool,&accounting,\
             Utc::now());crate::operation_observation::job(crate::operation_observation::Job::\
             BoundaryTick,pending,)"
        ),
        "{start_up}"
    );
    // 8p-4: the leg-facts reader runs its one statement (above) on the
    // connection its caller passes, so it opens none and sets no bound; nothing
    // outside it calls it or names its statement until 8p-5.
    let reader = "venue_ledger_store/leg_facts.rs";
    assert_eq!(outside("read_leg_facts", reader), only(boundary_completion));
    assert_eq!(outside("LEG_FACTS", reader), none);
}

/// C-3a §3.1's amendments of T8, over `sources`: `Err` names the first that
/// differs.
/// - the mark is called only by the ordinary tick's composition;
/// - `BoundaryReads` outside `boundary/` only where it is implemented, the read
///   owner; the clock evidence it extracts named only by the clock handle and
///   the read owner;
/// - the mark and completion roots opened only by the composition, the
///   publication root only by the daemon's ordinary tick;
/// - the kline's submission instrumented as one HTTP attempt to `klines`.
fn c3a_boundary_fences(sources: &[Source]) -> Result<(), String> {
    let set = |files: &[&str]| files.iter().map(|file| file.to_string()).collect::<BTreeSet<_>>();
    let naming = |needle: &str| -> BTreeSet<String> {
        sources
            .iter()
            .filter(|s| s.text.contains(needle))
            .map(|s| s.file.clone())
            .collect()
    };
    let outside = |needle: &str, owner: &str| -> BTreeSet<String> {
        naming(needle).into_iter().filter(|file| !file.starts_with(owner)).collect()
    };
    let (tick, reads) = ("boundary/tick.rs", "venue_clock_owner/reads.rs");
    let expected = [
        ("mark::kline_at", naming("mark::kline_at"), set(&[tick])),
        ("BoundaryReads", outside("BoundaryReads", "boundary/"), set(&[reads])),
        (
            "boundary_evidence(",
            naming("boundary_evidence("),
            set(&["venue_clock_owner/on_demand.rs", reads]),
        ),
        ("Job::BoundaryMark", naming("Job::BoundaryMark"), set(&[tick])),
        ("Job::BoundaryCompletion", naming("Job::BoundaryCompletion"), set(&[tick])),
        (
            "Job::BoundaryPublication",
            naming("Job::BoundaryPublication"),
            set(&["daemon.rs"]),
        ),
    ];
    for (what, found, wanted) in expected {
        if found != wanted {
            return Err(format!("{what} named by {found:?}, not {wanted:?}"));
        }
    }
    let mark = sources.iter().find(|s| s.file == "boundary/mark.rs").ok_or("no mark.rs")?;
    let kline = squeeze(&function(&mark.text, "pub(crate) async fn kline_at("));
    if !kline.contains("io_kind=5_u64,io_endpoint=8_u64") {
        return Err(format!("the kline's submission is not one HTTP attempt: {kline}"));
    }
    Ok(())
}

/// C-3a §3.1: boundary.rs's six 8p module declarations carry no blanket
/// dead-code allow (each dormant item has its own); `validity` keeps its.
fn c3a_no_blanket_allow(boundary: &str) -> Result<(), String> {
    for module in [
        "mark",
        "context",
        "completion_writes",
        "completion",
        "first_reset",
        "publication",
        "validity",
    ] {
        let declaration = format!("pub(crate) mod {module};");
        let at = boundary.find(&declaration).ok_or(format!("no {declaration}"))?;
        let head = &boundary[..at];
        let attributes = &head[head.rfind(";\n").map_or(0, |end| end + 2)..];
        let allowed = attributes.contains("allow(dead_code");
        if allowed != (module == "validity") {
            return Err(format!("{declaration} allowed: {allowed}: {attributes}"));
        }
    }
    Ok(())
}

/// Each C-3a amendment keeps its negative mutant: one more use where the
/// amended fence does not allow it, the span removed, or a blanket allow
/// re-added, is found.
#[test]
fn c3a_boundary_fences_refuse_their_mutants() {
    let sources = production_sources();
    c3a_boundary_fences(&sources).unwrap();
    let boundary = fs::read_to_string(src().join("boundary.rs")).unwrap();
    c3a_no_blanket_allow(&boundary).unwrap();
    for (file, added, why) in [
        (
            "daemon.rs",
            "let m = crate::boundary::mark::kline_at(r, k, t);",
            "a mark from the daemon",
        ),
        (
            "daemon.rs",
            "impl crate::boundary::tick::BoundaryReads for Other {}",
            "another boundary reads",
        ),
        ("daemon.rs", "let e = handle.boundary_evidence();", "the evidence elsewhere"),
        (
            "daemon.rs",
            "job(Job::BoundaryCompletion, w)",
            "a completion root in the daemon",
        ),
        ("daemon.rs", "job(Job::BoundaryMark, w)", "a mark root in the daemon"),
        (
            "boundary/tick.rs",
            "job(Job::BoundaryPublication, w)",
            "the publication root moved",
        ),
    ] {
        let mut mutated = sources.clone();
        let site = mutated.iter_mut().find(|s| s.file == file).expect(file);
        site.text.push_str(&format!("\n{added}\n"));
        assert!(c3a_boundary_fences(&mutated).is_err(), "{why} survived");
    }
    let mut unspanned = sources.clone();
    let mark = unspanned.iter_mut().find(|s| s.file == "boundary/mark.rs").unwrap();
    mark.text = mark.text.replace("io_endpoint = 8_u64", "io_endpoint = 9_u64");
    assert!(c3a_boundary_fences(&unspanned).is_err(), "the span changed survived");
    let allowed = boundary.replacen(
        "pub(crate) mod mark;",
        "#[cfg_attr(not(test), allow(dead_code, reason = \"x\"))]\npub(crate) mod mark;",
        1,
    );
    assert!(c3a_no_blanket_allow(&allowed).is_err(), "a blanket allow survived");
}

/// C-1b's amendments of 8m-6's certificate fences (C1b-DESIGN-r5 §4.1),
/// over `sources`: `Err` names the first set that differs.
/// - `CutoverEvidence for`: exactly the production evidence's module;
/// - `VenueFacts {` as a struct literal (an occurrence right after `->`, a
///   return type, is skipped): only the report's module, where its constructor
///   `VenueFacts::new` is;
/// - the report's users gain `cutover_evidence.rs` (its facts' constructor,
///   C6's observer trait), and so do the certificate's (the trait it
///   implements);
/// - the detector module's users are unchanged: C5's bound is computed in the
///   read owner without naming it.
fn c1b_certificate_fences(sources: &[Source]) -> Result<(), String> {
    let set = |files: &[&str]| files.iter().map(|file| file.to_string()).collect::<BTreeSet<_>>();
    let naming = |needle: &str| -> BTreeSet<String> {
        sources
            .iter()
            .filter(|s| s.text.contains(needle))
            .map(|s| s.file.clone())
            .collect()
    };
    let outside = |needle: &str, owner: &str| -> BTreeSet<String> {
        naming(needle).into_iter().filter(|file| !file.starts_with(owner)).collect()
    };
    let literals = |needle: &str| -> BTreeSet<String> {
        let literal = |text: &str| {
            text.match_indices(needle).any(|(at, _)| !text[..at].trim_end().ends_with("->"))
        };
        sources.iter().filter(|s| literal(&s.text)).map(|s| s.file.clone()).collect()
    };
    let evidence = "cutover_evidence.rs";
    let expected = [
        ("CutoverEvidence for", naming("CutoverEvidence for"), set(&[evidence])),
        ("VenueFacts {", literals("VenueFacts {"), set(&["cutover_report.rs"])),
        (
            "cutover_report",
            outside("cutover_report", "cutover_report"),
            set(&[
                "lib.rs",
                "cutover_tx.rs",
                "cutover_tx/tx2.rs",
                "cutover_certificate.rs",
                evidence,
            ]),
        ),
        (
            "cutover_certificate",
            outside("cutover_certificate", "cutover_certificate"),
            set(&["lib.rs", "api/cutover.rs", "daemon.rs", "stop.rs", evidence]),
        ),
        (
            "balance_reconciliation",
            outside("balance_reconciliation", "balance_reconciliation/"),
            set(&[
                "cutover_observation.rs",
                "lib.rs",
                "venue_ledger_store/cash/writer.rs",
                "venue_ledger_store/cash/reanchor.rs",
            ]),
        ),
    ];
    for (what, found, wanted) in expected {
        if found != wanted {
            return Err(format!("{what} named by {found:?}, not {wanted:?}"));
        }
    }
    // The constructor is the report's own; the evidence calls it.
    let report = sources.iter().find(|s| s.file == "cutover_report.rs").map(|s| squeeze(&s.text));
    if !report.is_some_and(|report| report.contains("pub(crate)fnnew(account:Result<")) {
        return Err("VenueFacts::new is not the report's".into());
    }
    Ok(())
}

/// Each C-1b amendment keeps its negative mutant: one more use where the
/// amended fence does not allow it is found.
#[test]
fn c1b_certificate_fences_refuse_their_mutants() {
    let sources = production_sources();
    c1b_certificate_fences(&sources).unwrap();
    // The return type alone is no literal: the real evidence has one.
    let evidence = source("cutover_evidence.rs");
    assert!(squeeze(&evidence).contains("asyncfnvenue(&self)->VenueFacts{"), "{evidence}");
    for (file, added, why) in [
        ("daemon.rs", "impl CutoverEvidence for Other {}", "a second evidence impl"),
        (
            "cutover_evidence.rs",
            "fn facts() -> VenueFacts { VenueFacts { account } }",
            "a VenueFacts literal outside the report",
        ),
        ("daemon.rs", "let facts = crate::cutover_report::evaluate;", "a report use"),
        (
            "venue.rs",
            "use crate::cutover_certificate::CutoverEvidence;",
            "a certificate use",
        ),
        (
            "venue_clock_owner/reads.rs",
            "let u = crate::balance_reconciliation::account_u(u2);",
            "the detector named by the read owner",
        ),
    ] {
        let mut mutated = sources.clone();
        let site = mutated.iter_mut().find(|s| s.file == file).expect(file);
        site.text.push_str(&format!("\n{added}\n"));
        assert!(c1b_certificate_fences(&mutated).is_err(), "{why} survived");
    }
}

/// `text` (production code) without its `#[cfg(feature = "crash-points")]`
/// items and statements: what a production build compiles.
fn without_crash_points(text: &str) -> String {
    let mut out = String::new();
    let (mut cursor, mut offset) = (0, 0);
    for line in text.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        if start >= cursor && squeeze(line).starts_with("#[cfg(feature=\"crash-points\")]") {
            out.push_str(&text[cursor..start]);
            cursor = item_end(text, start);
        }
    }
    out.push_str(&text[cursor.min(text.len())..]);
    out
}

/// C-7: robson-exec's production files (comments and `#[cfg(test)]` items
/// removed), each named `robson-exec/src/<path>`; its test files aside.
fn exec_sources() -> Vec<Source> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../robson-exec/src");
    let mut files = Vec::new();
    walk(&root, &mut files);
    files.sort();
    files
        .into_iter()
        .filter(|path| !path.file_name().unwrap().to_string_lossy().ends_with("tests.rs"))
        .map(|path| Source {
            file: format!("robson-exec/src/{}", path.strip_prefix(&root).unwrap().display()),
            text: production(&fs::read_to_string(&path).unwrap()),
        })
        .collect()
}

/// C-7-DESIGN-r2 §2 and r1 §2.1, over `robsond` and `robson-exec`: `Err`
/// names the first rule that differs.
/// - S1: the JWKS URL's environment is named only by the crash harness, and its
///   armed value is read only by the JWKS cache, under the feature;
/// - S2a/b/c: the wall offset is read only by the harness that arms it, the
///   native clock's realtime read and the daemon's wall, each under the
///   feature, and the harness module itself exists only with the feature;
/// - S2c: the daemon's wall has exactly three call sites, the balance budget's
///   clock and the non-trading start's and poll's `now`, so certification
///   (`cutover_*`) never names it.
fn c7_seam_fences(robsond: &[Source], exec: &[Source]) -> Result<(), String> {
    let set = |files: &[&str]| files.iter().map(|file| file.to_string()).collect::<BTreeSet<_>>();
    let all: Vec<&Source> = robsond.iter().chain(exec).collect();
    let naming = |needle: &str| -> BTreeSet<String> {
        all.iter().filter(|s| s.text.contains(needle)).map(|s| s.file.clone()).collect()
    };
    let text = |file: &str| -> Result<&str, String> {
        all.iter()
            .find(|s| s.file == file)
            .map(|s| s.text.as_str())
            .ok_or(format!("{file} is not production code"))
    };
    let harness = "robson-exec/src/crash_points.rs";
    let native = "robson-exec/src/venue_clock/native.rs";
    let (jwks, wall, budget) = ("google_jwks.rs", "wall.rs", "position_manager/balance_budget.rs");
    let expected = [
        ("JWKS_URL_ENV", set(&[harness])),
        ("WALL_OFFSET_ENV", set(&[harness])),
        ("crash_points::jwks_url(", set(&[jwks])),
        ("wall_offset_ns(", set(&[harness, native, wall])),
        ("wall::now(", set(&["daemon.rs", budget])),
    ];
    for (needle, wanted) in expected {
        let found = naming(needle);
        if found != wanted {
            return Err(format!("{needle} named by {found:?}, not {wanted:?}"));
        }
    }
    for file in [jwks, native, wall] {
        let built = without_crash_points(text(file)?);
        if built.contains("crash_points::") {
            return Err(format!("{file} reads the harness outside the feature: {built}"));
        }
    }
    let lib = squeeze(text("robson-exec/src/lib.rs")?);
    if !lib.contains("#[cfg(feature=\"crash-points\")]pubmodcrash_points;") {
        return Err("robson-exec's harness module is not feature-gated".into());
    }
    let counts = [("daemon.rs", 2), (budget, 1)];
    for (file, count) in counts {
        let found = text(file)?.matches("crate::wall::now()").count();
        if found != count {
            return Err(format!("{file} reads the wall {found} times, not {count}"));
        }
    }
    let clock = squeeze(&function(text(budget)?, "pub(crate) fn balance_now("));
    if !clock.ends_with("crate::wall::now()}") {
        return Err(format!("balance_now is not on the wall: {clock}"));
    }
    if !squeeze(text(wall)?).contains("pub(crate)fnnow()->DateTime<Utc>{letnow=Utc::now();") {
        return Err("the wall is not the system's plus the offset".into());
    }
    let poll = squeeze(&function(text("daemon.rs")?, "async fn non_trading_poll("));
    if !poll.contains("letnow=crate::wall::now();") {
        return Err(format!("the poll's now is not the wall: {poll}"));
    }
    Ok(())
}

/// Each C-7 seam fence keeps its negative mutant: the feature gate removed,
/// a use elsewhere, a fourth wall reader, or a reader back on `Utc::now()`.
#[test]
fn c7_seam_fences_refuse_their_mutants() {
    let (robsond, exec) = (production_sources(), exec_sources());
    c7_seam_fences(&robsond, &exec).unwrap();
    let gate = "#[cfg(feature = \"crash-points\")]";
    // (file, replaced, by): `replaced` empty appends `by` to the file.
    let cases = [
        ("google_jwks.rs", gate, "", "the JWKS read ungated"),
        ("wall.rs", gate, "", "the wall's offset ungated"),
        ("robson-exec/src/venue_clock/native.rs", gate, "", "the realtime offset ungated"),
        (
            "daemon.rs",
            "",
            "let u = robson_exec::crash_points::jwks_url();",
            "a JWKS read in the daemon",
        ),
        (
            "google_jwks.rs",
            "",
            "let e = std::env::var(JWKS_URL_ENV);",
            "the JWKS env read by the cache",
        ),
        (
            "daemon.rs",
            "",
            "let d = robson_exec::crash_points::wall_offset_ns();",
            "an offset reader in the daemon",
        ),
        (
            "cutover_certificate.rs",
            "",
            "let now = crate::wall::now();",
            "certification on the wall",
        ),
        ("daemon.rs", "", "let now = crate::wall::now();", "a fourth wall reader"),
        (
            "position_manager/balance_budget.rs",
            "crate::wall::now()\n",
            "Utc::now()\n",
            "balance_now off the wall",
        ),
        (
            "daemon.rs",
            "let now = crate::wall::now();",
            "let now = Utc::now();",
            "the poll off the wall",
        ),
        (
            "robson-exec/src/lib.rs",
            "#[cfg(feature = \"crash-points\")]\npub mod crash_points;",
            "pub mod crash_points;",
            "an ungated harness module",
        ),
    ];
    for (file, replaced, by, why) in cases {
        let (mut robsond, mut exec) = (robsond.clone(), exec.clone());
        let site = robsond.iter_mut().chain(exec.iter_mut()).find(|s| s.file == file).expect(file);
        let edited = match replaced {
            "" => format!("{}\n{by}\n", site.text),
            _ => site.text.replacen(replaced, by, 1),
        };
        assert_ne!(edited, site.text, "{why}: the mutant applies");
        site.text = edited;
        assert!(c7_seam_fences(&robsond, &exec).is_err(), "{why} survived");
    }
}

#[test]
fn the_crash_points_strip_removes_gated_items_and_statements() {
    let text = "fn f() {\n    let a = 1;\n    #[cfg(feature = \"crash-points\")]\n    let a = a + x::y(\n        2,\n    );\n    \
                #[cfg(feature = \"crash-points\")]\n    if let Some(u) = z() {\n        return u;\n    }\n    a\n}\n\
                #[cfg(feature = \"crash-points\")]\nfn g() -> u8 { 1 }\nfn h() {}\n";
    assert_eq!(squeeze(&without_crash_points(text)), "fnf(){leta=1;a}fnh(){}");
}

#[cfg(all(test, feature = "postgres"))]
#[path = "session_bounds_ps6/ps6_spot_source_guards.rs"]
mod ps6_guards;
