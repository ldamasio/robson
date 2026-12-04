//! Named crash points for the crash harness (ADR-0056 step 7).
//!
//! `crash_point!(NAME)` at a call site SIGKILLs this process when the harness
//! armed `NAME`, so a real `robsond` dies at a named place with no unwinding
//! and no shutdown path. Armed with [`STALL_ENV`] as well, the thread that
//! reaches `NAME` blocks there for good instead: an operation that never ends,
//! whatever the async runtime does. The call site expands to nothing without
//! the `crash-points` feature, and this module does not exist then. The feature
//! is rejected at compile time in a release build; production builds use
//! `--features postgres` (`Dockerfile`).
//!
//! To add a crash point, add one line to the table below and put
//! `crash_point!(ITS_NAME)` at the place.

#[cfg(not(debug_assertions))]
compile_error!(
    "feature `crash-points` must never be combined with a release build: it can SIGKILL the \
     process and redirect the venue connection"
);

use std::{io::Write, sync::OnceLock, time::Duration};

macro_rules! crash_points {
    ($($constant:ident = $name:literal;)*) => {
        $(pub const $constant: &str = $name;)*
        /// Every crash point; arming any other name is refused.
        pub const ALL: &[&str] = &[$($name),*];
    };
}

crash_points! {
    // The entry order is about to be handed to the venue adapter.
    ENTRY_BEFORE_SEND = "entry_before_send";
    // The venue answered the entry order; nothing has recorded the answer.
    ENTRY_AFTER_ACK = "entry_after_ack";
    // A protective stop's intent is committed; the request has not left.
    PROTECTION_BEFORE_SEND = "protection_before_send";
    // A stop passed its check; the clean-stop marker is not written yet.
    STOP_BEFORE_MARKER = "stop_before_marker";
    // The clean-stop marker is written; the process has not exited.
    STOP_AFTER_MARKER = "stop_after_marker";
    // The startup phase holds its permit; the startup scan has not run.
    STARTUP_BEFORE_SCAN = "startup_before_scan";
    // A startup repair applied a page of a suspended stream and recorded its
    // checkpoint; the next page has not started.
    REPAIR_AFTER_PAGE = "repair_after_page";
    // The cash writer read its context holding the accounting rows (8l-3b).
    CASH_AFTER_CONTEXT = "cash_after_context";
    // The cash writer sent its writes; COMMIT is not sent (8l-3b).
    CASH_BEFORE_COMMIT = "cash_before_commit";
    // The re-anchor holds O1; O2 is not requested (8l-5a).
    REANCHOR_AFTER_O1 = "reanchor_after_o1";
    // The re-anchor sent its write; COMMIT is not sent (8l-5b).
    REANCHOR_BEFORE_COMMIT = "reanchor_before_commit";
    // A balance account's pending boundary snapshot rows are committed;
    // nothing after them has run (ADR-0056 step 8p-2).
    BOUNDARY_AFTER_PENDING = "boundary_after_pending";
    // The cutover's run is committed pending; tx2 has not begun (8m-4).
    CUTOVER_AFTER_TX1 = "cutover_after_tx1";
    // The cutover's recalibration is committed; its apply and tx2b have not
    // run (8m-4).
    CUTOVER_AFTER_TX2_APPEND = "cutover_after_tx2_append";
    // tx2b, the cutover anchor and the pending activation basis, is
    // committed; O1, O2 and completion have not run (8m-4).
    CUTOVER_AFTER_TX2 = "cutover_after_tx2";
    // Completion is committed: the run complete, its activation basis
    // certified; the clean stop has not run (8m-5b).
    CUTOVER_AFTER_COMPLETE = "cutover_after_complete";

    // An exact monthly revision is committed before its first reset (8p-5).
    BOUNDARY_AFTER_COMPLETE = "boundary_after_complete";
    // A month's first boundary reset and its reset and publication pointers
    // are committed; its apply has not run (ADR-0056 step 8p-6).
    BOUNDARY_AFTER_RESET_APPEND = "boundary_after_reset_append";
    // A month's boundary recalibration and its publication pointer are
    // committed; its guarded apply has not run (ADR-0056 step 8p-6).
    BOUNDARY_AFTER_RECAL_APPEND = "boundary_after_recal_append";
}

/// Crash point to arm.
pub const POINT_ENV: &str = "ROBSON_CRASH_POINT";
/// File that receives the point's name just before the process kills itself.
pub const MARKER_FILE_ENV: &str = "ROBSON_CRASH_MARKER_FILE";
/// Seconds after which the process SIGKILLs itself, whatever it is doing, so a
/// stuck child outlives neither its test nor a killed test runner.
pub const WATCHDOG_ENV: &str = "ROBSON_CRASH_WATCHDOG_SECS";
/// Loopback base URL of the fake venue that replaces every Binance REST host.
pub const VENUE_URL_ENV: &str = "ROBSON_HARNESS_VENUE_URL";
/// Set to `1` to stall the thread at the armed point instead of killing.
pub const STALL_ENV: &str = "ROBSON_CRASH_STALL";
/// Loopback JWKS URL that replaces Google's certs URL (C-7 S1): accepted only
/// as `http://127.0.0.1:<port>/<path>`.
pub const JWKS_URL_ENV: &str = "ROBSON_HARNESS_JWKS_URL";
/// Milliseconds added to the process's wall clock (C-7 S2a): an integer of at
/// most 100 days either way.
pub const WALL_OFFSET_ENV: &str = "ROBSON_HARNESS_WALL_OFFSET_MS";
/// The wall offset's bound: 100 days.
const MAX_WALL_OFFSET_MS: i64 = 100 * 24 * 60 * 60 * 1_000;

static ARMED: OnceLock<Option<Armed>> = OnceLock::new();
static HARNESS: OnceLock<Harness> = OnceLock::new();

/// The harness's loopback JWKS and wall offset (C-7), as armed.
#[derive(Debug, Default, PartialEq, Eq)]
struct Harness {
    jwks_url: Option<String>,
    wall_offset_ms: i64,
}

struct Armed {
    point: &'static str,
    marker_file: Option<String>,
    stall: bool,
}

/// Validate the harness environment and arm it. Call first in `main`.
///
/// # Panics
/// With `ROBSON_ENV=production`, an unknown crash point or an invalid watchdog.
pub fn arm_from_env() {
    let environment = std::env::var("ROBSON_ENV").unwrap_or_default();
    let requested = std::env::var(POINT_ENV).ok();
    let marker_file = std::env::var(MARKER_FILE_ENV).ok();
    let stall = std::env::var(STALL_ENV).is_ok_and(|value| value == "1");
    let armed = resolve(&environment, requested.as_deref(), marker_file, stall)
        .unwrap_or_else(|refused| panic!("crash harness refused: {refused}"));
    let _ = ARMED.set(armed);
    let jwks_url = std::env::var(JWKS_URL_ENV).ok();
    let wall_offset = std::env::var(WALL_OFFSET_ENV).ok();
    let harness = resolve_harness(jwks_url.as_deref(), wall_offset.as_deref())
        .unwrap_or_else(|refused| panic!("crash harness refused: {refused}"));
    let _ = HARNESS.set(harness);

    if let Ok(seconds) = std::env::var(WATCHDOG_ENV) {
        let seconds: u64 = seconds
            .parse()
            .unwrap_or_else(|_| panic!("crash harness refused: invalid {WATCHDOG_ENV}"));
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(seconds));
            kill_self();
        });
    }
}

fn resolve(
    environment: &str,
    requested: Option<&str>,
    marker_file: Option<String>,
    stall: bool,
) -> Result<Option<Armed>, String> {
    if matches!(environment.to_lowercase().as_str(), "production" | "prod") {
        return Err("a crash-points build must not run with ROBSON_ENV=production".to_string());
    }
    let Some(requested) = requested else {
        return Ok(None);
    };
    let point = ALL
        .iter()
        .find(|known| **known == requested)
        .ok_or_else(|| format!("unknown crash point {requested}; known: {ALL:?}"))?;
    Ok(Some(Armed { point, marker_file, stall }))
}

/// The harness's JWKS URL and wall offset: a JWKS URL only on
/// `http://127.0.0.1:<port>/<path>`, an offset only as an integer of at most
/// 100 days in milliseconds either way.
fn resolve_harness(jwks_url: Option<&str>, wall_offset: Option<&str>) -> Result<Harness, String> {
    if let Some(url) = jwks_url {
        let rest = url
            .strip_prefix("http://127.0.0.1:")
            .ok_or_else(|| format!("{JWKS_URL_ENV} must be http://127.0.0.1:<port>/<path>"))?;
        let (port, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let port_ok = !port.is_empty()
            && port.bytes().all(|b| b.is_ascii_digit())
            && port.parse::<u16>().is_ok_and(|port| port != 0);
        if !port_ok || !path.starts_with('/') {
            return Err(format!("{JWKS_URL_ENV} must be http://127.0.0.1:<port>/<path>"));
        }
    }
    let wall_offset_ms = match wall_offset {
        None => 0,
        Some(text) => text
            .parse::<i64>()
            .ok()
            .filter(|ms| ms.unsigned_abs() <= MAX_WALL_OFFSET_MS.unsigned_abs())
            .ok_or_else(|| format!("{WALL_OFFSET_ENV} must be an integer of at most 100 days"))?,
    };
    Ok(Harness {
        jwks_url: jwks_url.map(str::to_string),
        wall_offset_ms,
    })
}

/// The armed loopback JWKS URL (C-7 S1); `None` unarmed.
pub fn jwks_url() -> Option<&'static str> {
    HARNESS.get()?.jwks_url.as_deref()
}

/// The armed wall offset in nanoseconds (C-7 S2a); 0 unarmed.
pub fn wall_offset_ns() -> i128 {
    #[cfg(test)]
    if let Some(offset) = TEST_WALL_OFFSET_NS.with(std::cell::Cell::get) {
        return offset;
    }
    HARNESS
        .get()
        .map_or(0, |harness| i128::from(harness.wall_offset_ms) * 1_000_000)
}

#[cfg(test)]
thread_local! {
    static TEST_WALL_OFFSET_NS: std::cell::Cell<Option<i128>> = const { std::cell::Cell::new(None) };
}

/// Run `body` on this thread with the wall offset `offset_ns` (unit tests
/// only: the armed value is process-wide).
#[cfg(test)]
pub(crate) fn with_wall_offset<T>(offset_ns: i128, body: impl FnOnce() -> T) -> T {
    TEST_WALL_OFFSET_NS.with(|cell| cell.set(Some(offset_ns)));
    let out = body();
    TEST_WALL_OFFSET_NS.with(|cell| cell.set(None));
    out
}

/// Die here if `point` is the armed crash point, or stall here when armed to.
/// Reached through [`crash_point!`](crate::crash_point).
pub fn hit(point: &'static str) {
    let Some(armed) = ARMED.get_or_init(|| None) else {
        return;
    };
    if armed.point != point {
        return;
    }
    if let Some(path) = &armed.marker_file {
        let mut file = std::fs::File::create(path).expect("crash marker file");
        file.write_all(point.as_bytes()).expect("write crash marker");
        file.sync_all().expect("sync crash marker");
    }
    if armed.stall {
        loop {
            std::thread::park();
        }
    }
    kill_self();
}

fn kill_self() -> ! {
    // SAFETY: `kill` takes no pointers; this only signals this process.
    unsafe {
        libc::kill(libc::getpid(), libc::SIGKILL);
    }
    // Delivery is not synchronous for every thread. Nothing runs past here.
    loop {
        std::thread::park();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_is_refused_with_or_without_a_point() {
        for environment in ["production", "PROD"] {
            assert!(resolve(environment, None, None, false).is_err());
            assert!(resolve(environment, Some(ENTRY_AFTER_ACK), None, true).is_err());
        }
    }

    #[test]
    fn only_a_known_point_arms() {
        assert!(resolve("test", Some("nonexistent"), None, false).is_err());
        let armed = resolve("test", Some(ENTRY_BEFORE_SEND), None, true).unwrap().unwrap();
        assert_eq!((armed.point, armed.stall), (ENTRY_BEFORE_SEND, true));
        assert!(resolve("test", None, None, true).unwrap().is_none());
    }

    #[test]
    fn an_unarmed_hit_is_inert() {
        hit(ENTRY_AFTER_ACK);
    }

    /// C-7 S1, S2a: an offset parses within 100 days either way; a
    /// non-integer and 101 days are refused; a JWKS URL is accepted only on
    /// 127.0.0.1 with a port and a path. Unarmed, the offset is 0 and there is
    /// no JWKS URL.
    #[test]
    fn the_harness_offset_and_jwks_url_are_bounded() {
        let day = 24 * 60 * 60 * 1_000_i64;
        assert_eq!(resolve_harness(None, None).unwrap(), Harness::default());
        for ms in [0, 1, -1, 100 * day, -100 * day, 59 * day + 7] {
            let armed = resolve_harness(None, Some(&ms.to_string())).unwrap();
            assert_eq!(armed.wall_offset_ms, ms);
        }
        for refused in [
            "",
            "1.5",
            "1e3",
            "ten",
            " 1",
            &(100 * day + 1).to_string(),
            &(101 * day).to_string(),
            &(-101 * day).to_string(),
            "9223372036854775808",
        ] {
            assert!(resolve_harness(None, Some(refused)).is_err(), "{refused:?}");
        }
        let url = "http://127.0.0.1:4242/jwks";
        assert_eq!(resolve_harness(Some(url), None).unwrap().jwks_url.as_deref(), Some(url));
        for refused in [
            "https://www.googleapis.com/oauth2/v3/certs",
            "http://localhost:4242/jwks",
            "http://127.0.0.2:4242/jwks",
            "https://127.0.0.1:4242/jwks",
            "http://127.0.0.1/jwks",
            "http://127.0.0.1:0/jwks",
            "http://127.0.0.1:65536/jwks",
            "http://127.0.0.1:4242",
            "http://127.0.0.1:42a/jwks",
            "http://127.0.0.1:4242@evil.example/jwks",
            "http://127.0.0.1.evil.example:4242/jwks",
        ] {
            assert!(resolve_harness(Some(refused), None).is_err(), "{refused}");
        }
        assert_eq!(wall_offset_ns(), 0);
        assert_eq!(with_wall_offset(-7, wall_offset_ns), -7);
        assert_eq!(wall_offset_ns(), 0);
    }
}
