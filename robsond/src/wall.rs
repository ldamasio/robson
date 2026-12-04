//! The daemon's wall clock for the month boundary and the balance budget
//! (C-7 S2c): `Utc::now()`, and in a `crash-points` build the harness's armed
//! wall offset added, so the boundary rehearsal through the real binary can
//! run a process at another wall time. Exactly three readers use it: the
//! balance budget's clock (`balance_now`), and the non-trading start's and
//! the non-trading poll's `now`. Certification stays on the clock its fence
//! compares (the database's), never this one.

use chrono::{DateTime, Utc};

/// The wall clock: `Utc::now()`, plus the armed offset in a `crash-points`
/// build (0 unarmed).
pub(crate) fn now() -> DateTime<Utc> {
    let now = Utc::now();
    #[cfg(feature = "crash-points")]
    let now = now
        + chrono::TimeDelta::nanoseconds(
            i64::try_from(robson_exec::crash_points::wall_offset_ns())
                .expect("the armed offset is bounded to 100 days"),
        );
    now
}

#[cfg(test)]
mod tests {
    /// Unarmed (as every in-process test is), the wall is the system's.
    #[test]
    fn an_unarmed_wall_is_the_system_wall() {
        let before = chrono::Utc::now();
        let now = super::now();
        let after = chrono::Utc::now();
        assert!(before <= now && now <= after);
    }
}
