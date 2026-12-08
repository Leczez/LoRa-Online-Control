//! Clock and SportIdent time helpers — pure, host-tested (no ESP-IDF).
//! See docs/superpowers/specs/2026-12-08-si-master-clock-sync-design.md.

const DAY: i64 = 86_400;
const HALF_DAY: i64 = 43_200;

/// An SI master clock further off than this (s) is "out of sync".
pub const WARN_OFFSET_S: i32 = 120;

pub fn out_of_sync(offset_s: i32) -> bool {
    offset_s.abs() > WARN_OFFSET_S
}

/// While the master's offset is unknown, GET TIME is retried this often (s).
pub const MEASURE_RETRY_S: u64 = 60;

/// Whether the SI thread should read the master's clock now: once the
/// node's clock is synced and the offset isn't known yet — the master
/// usually connects before the first beacon — then every MEASURE_RETRY_S
/// while it stays unknown (e.g. a master that doesn't answer GET TIME).
pub fn should_measure(offset_known: bool, synced: bool, secs_since_last_try: Option<u64>) -> bool {
    synced && !offset_known && secs_since_last_try.is_none_or(|s| s >= MEASURE_RETRY_S)
}

/// For the heartbeat's i16 field.
pub fn clamp_i16(v: i32) -> i16 {
    v.clamp(-(i16::MAX as i32), i16::MAX as i32) as i16
}

/// Seconds since local midnight.
pub fn local_seconds_of_day(unix_s: i64, utc_offset_s: i32) -> u32 {
    (unix_s + utc_offset_s as i64).rem_euclid(DAY) as u32
}

/// (year, month, day) from days since 1970-01-01 — Howard Hinnant's
/// civil_from_days.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (y, m, d)
}

/// The 7 bytes of SI SET TIME (`0xF6`) for this moment in local time:
/// year % 100, month, day, `(day_of_week << 1) | pm` (0 = Sunday), seconds
/// within the 12-hour half (big-endian), 1/256 s.
pub fn si_time_bytes(unix_ms: i64, utc_offset_s: i32) -> [u8; 7] {
    let local_ms = unix_ms + utc_offset_s as i64 * 1000;
    let days = local_ms.div_euclid(DAY * 1000);
    let ms_of_day = local_ms.rem_euclid(DAY * 1000);
    let (y, m, d) = civil_from_days(days);
    let dow = (days + 4).rem_euclid(7) as u8; // 1970-01-01 was a Thursday
    let secs = ms_of_day / 1000;
    let pm = (secs >= HALF_DAY) as u8;
    let half = ((secs % HALF_DAY) as u16).to_be_bytes();
    let sub = ((ms_of_day % 1000) * 256 / 1000) as u8;
    [y.rem_euclid(100) as u8, m as u8, d as u8, (dow << 1) | pm, half[0], half[1], sub]
}

/// Seconds since midnight from SI time bytes (as `si_time_bytes` writes or
/// GET TIME returns).
pub fn si_seconds_of_day(bytes: &[u8; 7]) -> u32 {
    (bytes[3] & 1) as u32 * HALF_DAY as u32 + u16::from_be_bytes([bytes[4], bytes[5]]) as u32
}

/// How far `master_s` is ahead of `node_s` (both seconds of day), the
/// short way round midnight: -43200..43200.
pub fn offset_s(master_s: u32, node_s: u32) -> i32 {
    wrap(master_s as i64 - node_s as i64, DAY)
}

/// As `offset_s`, for a 12-hour master time (autosend punches carry no
/// AM/PM): compared modulo 12 hours.
pub fn offset_12h_s(master_12h_s: u32, node_s: u32) -> i32 {
    wrap(master_12h_s as i64 - node_s as i64, HALF_DAY)
}

fn wrap(diff: i64, period: i64) -> i32 {
    let d = diff.rem_euclid(period);
    (if d > period / 2 { d - period } else { d }) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    const Y2K: i64 = 946_684_800; // 2000-01-01T00:00:00Z, a Saturday

    #[test]
    fn si_time_bytes_match_sportident_vectors() {
        assert_eq!(si_time_bytes(Y2K * 1000, 0), [0x00, 0x01, 0x01, 0x0C, 0x00, 0x00, 0x00]);
        assert_eq!(si_time_bytes((Y2K + 43_200) * 1000, 0), [0x00, 0x01, 0x01, 0x0D, 0x00, 0x00, 0x00]);
        assert_eq!(si_time_bytes((Y2K + 43_199) * 1000 + 250, 0), [0x00, 0x01, 0x01, 0x0C, 0xA8, 0xBF, 0x40]);
        // Local time: 23:00 UTC on 1999-12-31 is 00:00 on 2000-01-01 at +01:00.
        assert_eq!(si_time_bytes((Y2K - 3600) * 1000, 3600), [0x00, 0x01, 0x01, 0x0C, 0x00, 0x00, 0x00]);
        // 2026-12-08 (a Tuesday) 21:04:05 at +01:00.
        assert_eq!(si_time_bytes(1_796_760_245_000, 3600), [26, 12, 8, (2 << 1) | 1, 0x7F, 0x85, 0]);
    }

    #[test]
    fn si_seconds_of_day_reads_back() {
        assert_eq!(si_seconds_of_day(&[0, 1, 1, 0x0C, 0, 0, 0]), 0);
        assert_eq!(si_seconds_of_day(&[0, 1, 1, 0x0D, 0, 0, 0]), 43_200);
        assert_eq!(si_seconds_of_day(&[0, 1, 1, 0x0C, 0xA8, 0xBF, 0x40]), 43_199);
        assert_eq!(si_seconds_of_day(&si_time_bytes(1_796_760_245_000, 3600)), 21 * 3600 + 4 * 60 + 5);
    }

    #[test]
    fn local_seconds_of_day_with_offset_and_dst() {
        assert_eq!(local_seconds_of_day(Y2K, 0), 0);
        assert_eq!(local_seconds_of_day(Y2K, 3600), 3600);
        assert_eq!(local_seconds_of_day(Y2K, 7200), 7200, "summer time");
        assert_eq!(local_seconds_of_day(Y2K - 1, 0), 86_399);
        assert_eq!(local_seconds_of_day(Y2K, -3600), 86_400 - 3600);
    }

    #[test]
    fn offsets_take_the_short_way_round() {
        assert_eq!(offset_s(86_398, 3), -5, "master 23:59:58, node 00:00:03");
        assert_eq!(offset_s(3, 86_398), 5);
        assert_eq!(offset_s(11 * 3600 + 11520, 11 * 3600), 11_520);
        assert_eq!(offset_12h_s(43_198, 43_203), -5, "master 11:59:58 (12-h), node 12:00:03");
        assert_eq!(offset_12h_s(3, 43_198 + 43_200), 5, "node 23:59:58, master 00:00:03 (12-h)");
        assert_eq!(offset_12h_s(100, 100 + 43_200), 0, "PM punch vs PM node");
    }

    #[test]
    fn measure_once_synced_and_retry_while_unknown() {
        assert!(!should_measure(false, false, None), "never before the clock is synced");
        assert!(should_measure(false, true, None), "as soon as it syncs (master was connected earlier)");
        assert!(!should_measure(false, true, Some(30)));
        assert!(should_measure(false, true, Some(MEASURE_RETRY_S)));
        assert!(!should_measure(true, true, Some(10_000)), "known: punches keep it current");
    }

    #[test]
    fn warning_threshold_and_clamp() {
        assert_eq!(WARN_OFFSET_S, 120);
        assert!(!out_of_sync(120) && !out_of_sync(-120));
        assert!(out_of_sync(121) && out_of_sync(-121));
        assert_eq!(clamp_i16(40_000), 32_767);
        assert_eq!(clamp_i16(-40_000), -32_767);
        assert_eq!(clamp_i16(-200), -200);
    }
}
