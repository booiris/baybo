//! Unix-microsecond <-> `DateTime<Utc>` conversion helpers.
//!
//! Every timestamp column in the sqlite schema stores an `INTEGER`
//! count of microseconds since the Unix epoch. Going through these
//! helpers keeps the unit explicit at every site.
//!
//! µs is a deliberate compromise:
//! - chrono's `timestamp_micros()` is infallible (i64 µs covers
//!   ±292,000 years, well outside any plausible `DateTime`)
//! - finer than ms, so sub-millisecond span ordering survives
//!   round-trip — useful for fast local tool calls
//! - session and turn timestamps additionally keep the sub-microsecond
//!   remainder in a separate column for lossless recovery.
//!
//! API surfaces (gateway HTTP / OpenAPI / web UI) are not expected
//! to expose µs directly — they serialize `DateTime<Utc>` as RFC3339
//! and convert to whatever unit the consumer expects.

use chrono::{DateTime, Utc};

/// Encode a `DateTime<Utc>` for storage as `INTEGER` µs.
pub(crate) fn to_us(dt: DateTime<Utc>) -> i64 {
    dt.timestamp_micros()
}

/// Decode an `INTEGER` µs column back to `DateTime<Utc>`. Returns
/// `None` only if a row carries an out-of-range value (impossible in
/// practice — `to_us` accepts every chrono `DateTime`); callers map
/// that to their store-specific error rather than silently falling back
/// to `now()`, which would mask DB corruption by extending TTLs and
/// hiding bugs.
pub(crate) fn from_us(us: i64) -> Option<DateTime<Utc>> {
    DateTime::<Utc>::from_timestamp_micros(us)
}

/// `Utc::now()` as Unix µs.
pub(crate) fn now_us() -> i64 {
    to_us(Utc::now())
}

const NS_PER_US: u32 = 1_000;

pub(super) fn subus_ns(at: DateTime<Utc>) -> u32 {
    at.timestamp_subsec_nanos() % NS_PER_US
}

pub(super) fn from_parts(us: i64, ns: u32) -> anyhow::Result<DateTime<Utc>> {
    anyhow::ensure!(ns < NS_PER_US, "invalid timestamp remainder");
    from_us(us)
        .and_then(|at| at.checked_add_signed(chrono::TimeDelta::nanoseconds(ns.into())))
        .ok_or_else(|| anyhow::anyhow!("timestamp out of range"))
}
