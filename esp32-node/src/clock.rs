//! The node's clock, synced from the base station's beacon (the ESP32 has no
//! battery-backed clock, so it starts at 1970 on every boot). Until the first
//! beacon the clock is "not synced": the node then never sets an SI master
//! and reports no master offset.
//! See docs/superpowers/specs/2026-12-08-si-master-clock-sync-design.md.

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

// ESP-IDF's newlib has settimeofday, but the libc crate doesn't declare it
// for that target.
extern "C" {
    fn settimeofday(tv: *const libc::timeval, tz: *const libc::c_void) -> libc::c_int;
}

static SYNCED: AtomicBool = AtomicBool::new(false);
static UTC_OFFSET_S: AtomicI32 = AtomicI32::new(0);

/// Sets the system clock from a beacon: its time plus how long it took on
/// air (the base stamps it just before sending).
pub fn set_from_beacon(unix_s: u32, offset_quarters: i8, airtime_us: u64) {
    let us = unix_s as i64 * 1_000_000 + airtime_us as i64;
    let tv = libc::timeval { tv_sec: (us / 1_000_000) as libc::time_t, tv_usec: (us % 1_000_000) as libc::suseconds_t };
    // SAFETY: a valid timeval and no timezone.
    if unsafe { settimeofday(&tv, std::ptr::null()) } != 0 {
        log::warn!("clock: settimeofday failed");
        return;
    }
    UTC_OFFSET_S.store(offset_quarters as i32 * 900, Ordering::SeqCst);
    if !SYNCED.swap(true, Ordering::SeqCst) {
        log::info!("clock: synced from beacon ({} UTC, offset {} s)", unix_s, offset_quarters as i32 * 900);
    }
}

pub fn synced() -> bool {
    SYNCED.load(Ordering::SeqCst)
}

pub fn utc_offset_s() -> i32 {
    UTC_OFFSET_S.load(Ordering::SeqCst)
}

/// Milliseconds since 1970 UTC, once synced.
pub fn now_unix_ms() -> Option<i64> {
    if !synced() {
        return None;
    }
    SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|d| d.as_millis() as i64)
}

/// Seconds since local midnight, once synced.
pub fn local_seconds_of_day() -> Option<u32> {
    now_unix_ms().map(|ms| crate::si_clock::local_seconds_of_day(ms.div_euclid(1000), utc_offset_s()))
}
