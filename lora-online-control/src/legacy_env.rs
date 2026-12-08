//! Setting names from before 0.5.0 (lora-server's `LORA_*`, roc-server's
//! `ROC_SERVER_*`, the competition monitor's `DASHBOARD_*`), still read
//! during 0.5.x when the `LOC_*` name isn't set.

/// Each `LOC_*` setting and the 0.4.x names it replaces, first match wins.
/// Settings that only existed for the split into three programs
/// (LORA_PUSH_*, LORA_RELAY, LORA_DEST, LORA_HEALTH_*, LORA_ROC_HEALTH_URL,
/// LORA_DASHBOARD_URL, ROC_SERVER_LORA_HEALTH_URL, ROC_SERVER_DASHBOARD_URL,
/// DASHBOARD_LISTEN/LORA_URL/ROC_URL, DASHBOARD_PUSH_*) are not here.
pub const LEGACY_NAMES: &[(&str, &[&str])] = &[
    ("LOC_RESET_PIN", &["LORA_RESET_PIN"]),
    ("LOC_DIO0_PIN", &["LORA_DIO0_PIN"]),
    ("LOC_SF", &["LORA_SF"]),
    ("LOC_BW_HZ", &["LORA_BW_HZ"]),
    ("LOC_CR", &["LORA_CR"]),
    ("LOC_SYNC_WORD", &["LORA_SYNC_WORD"]),
    ("LOC_FREQ", &["LORA_FREQ"]),
    ("LOC_ADDR", &["LORA_ADDR"]),
    ("LOC_POWER", &["LORA_POWER"]),
    ("LOC_HEARTBEAT_INTERVAL", &["LORA_HEARTBEAT_INTERVAL"]),
    ("LOC_EXPECTED_NODES", &["LORA_EXPECTED_NODES"]),
    ("LOC_TEST_CARD_ID", &["LORA_TEST_CARD_ID"]),
    ("LOC_BEACON_INTERVAL", &["LORA_BEACON_INTERVAL"]),
    ("LOC_FIRMWARE_DIR", &["LORA_FIRMWARE_DIR"]),
    // roc-server's ID is the one MeOS was using.
    ("LOC_COMPETITION_ID", &["ROC_SERVER_COMPETITION_ID", "LORA_COMPETITION_ID"]),
    // roc-server's port is the one MeOS polls; lora-server's web port is
    // the legacy one.
    ("LOC_LISTEN", &["ROC_SERVER_LISTEN"]),
    ("LOC_LEGACY_LISTEN", &["LORA_WEB_LISTEN"]),
    // The 0.4.x databases, read once by the first-start import (import.rs).
    ("LOC_ROC_IMPORT_DB", &["ROC_SERVER_DB"]),
    ("LOC_LORA_IMPORT_DB", &["LORA_PUNCH_DB"]),
    ("LOC_MONITOR_NODE_WARN_SECS", &["DASHBOARD_NODE_WARN_SECS"]),
    ("LOC_MONITOR_NODE_ALARM_SECS", &["DASHBOARD_NODE_ALARM_SECS"]),
    ("LOC_MONITOR_NEVER_HEARD_GRACE_SECS", &["DASHBOARD_NEVER_HEARD_GRACE_SECS"]),
    ("LOC_MONITOR_MEOS_POLL_WARN_SECS", &["DASHBOARD_MEOS_POLL_WARN_SECS"]),
    ("LOC_MONITOR_MEOS_POLL_ALARM_SECS", &["DASHBOARD_MEOS_POLL_ALARM_SECS"]),
    ("LOC_MONITOR_REJECT_WINDOW_SECS", &["DASHBOARD_REJECT_WINDOW_SECS"]),
    ("LOC_MONITOR_UNFETCHED_WARN_SECS", &["DASHBOARD_UNFETCHED_WARN_SECS"]),
    ("LOC_MONITOR_UNFETCHED_ALARM_SECS", &["DASHBOARD_UNFETCHED_ALARM_SECS"]),
    ("LOC_MONITOR_BASE_TEMP_WARN_C", &["DASHBOARD_BASE_TEMP_WARN_C"]),
    ("LOC_MONITOR_BASE_TEMP_ALARM_C", &["DASHBOARD_BASE_TEMP_ALARM_C"]),
    ("LOC_MONITOR_CHIP_TEMP_WARN_C", &["DASHBOARD_CHIP_TEMP_WARN_C"]),
    ("LOC_MONITOR_CHIP_TEMP_ALARM_C", &["DASHBOARD_CHIP_TEMP_ALARM_C"]),
    ("LOC_MONITOR_BATTERY_TEMP_WARN_C", &["DASHBOARD_BATTERY_TEMP_WARN_C"]),
    ("LOC_MONITOR_BATTERY_TEMP_ALARM_C", &["DASHBOARD_BATTERY_TEMP_ALARM_C"]),
];

/// For every `LOC_*` name that `get` doesn't have but an old name does:
/// (the `LOC_*` name, its value) to set, and the old names that were used
/// (main() logs one warning per name).
pub fn apply(get: impl Fn(&str) -> Option<String>) -> (Vec<(String, String)>, Vec<String>) {
    let (mut set, mut used) = (Vec::new(), Vec::new());
    for (new, olds) in LEGACY_NAMES {
        if get(new).is_some() {
            continue;
        }
        if let Some((old, value)) = olds.iter().find_map(|old| get(old).map(|v| (old, v))) {
            set.push((new.to_string(), value));
            used.push(old.to_string());
        }
    }
    (set, used)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn run(vars: &[(&str, &str)]) -> (Vec<(String, String)>, Vec<String>) {
        let env: HashMap<String, String> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        apply(|k| env.get(k).cloned())
    }

    #[test]
    fn old_name_used_when_new_unset() {
        let (set, used) = run(&[("LORA_SF", "11")]);
        assert_eq!(set, vec![("LOC_SF".to_string(), "11".to_string())]);
        assert_eq!(used, vec!["LORA_SF".to_string()]);
    }

    #[test]
    fn new_name_wins_over_old() {
        let (set, used) = run(&[("LORA_SF", "11"), ("LOC_SF", "12")]);
        assert!(set.is_empty() && used.is_empty());
    }

    #[test]
    fn dashboard_names_map_to_monitor() {
        let (set, _) = run(&[("DASHBOARD_NODE_WARN_SECS", "200")]);
        assert_eq!(set, vec![("LOC_MONITOR_NODE_WARN_SECS".to_string(), "200".to_string())]);
    }

    #[test]
    fn roc_names_map() {
        let (set, _) = run(&[("ROC_SERVER_COMPETITION_ID", "a"), ("LORA_COMPETITION_ID", "b"), ("ROC_SERVER_DB", "/data/punches.db")]);
        assert!(set.contains(&("LOC_COMPETITION_ID".to_string(), "a".to_string())), "roc-server's ID wins: {set:?}");
        assert!(set.contains(&("LOC_ROC_IMPORT_DB".to_string(), "/data/punches.db".to_string())));
        assert_eq!(set.iter().filter(|(k, _)| k == "LOC_COMPETITION_ID").count(), 1);
    }

    #[test]
    fn old_ports_map() {
        let (set, _) = run(&[("ROC_SERVER_LISTEN", "0.0.0.0:9000"), ("LORA_WEB_LISTEN", "0.0.0.0:9002"), ("LORA_PUNCH_DB", "/x.db")]);
        assert!(set.contains(&("LOC_LISTEN".to_string(), "0.0.0.0:9000".to_string())));
        assert!(set.contains(&("LOC_LEGACY_LISTEN".to_string(), "0.0.0.0:9002".to_string())));
        assert!(set.contains(&("LOC_LORA_IMPORT_DB".to_string(), "/x.db".to_string())));
    }

    #[test]
    fn removed_settings_are_not_mapped() {
        let (set, used) = run(&[("LORA_PUSH_TO", "http://x"), ("LORA_RELAY", "true"), ("DASHBOARD_LORA_URL", "http://y")]);
        assert!(set.is_empty() && used.is_empty());
    }
}
