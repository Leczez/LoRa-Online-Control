// dashboard/src/rules.rs
//
// Turns both services' status into the list of problems the dashboard's
// banner shows. Pure (no I/O, no clock) so every threshold is unit-tested.

use serde::Serialize;

use crate::status::{LoraStatus, RocStatus};


#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Warn,
    Alarm,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    pub level: Level,
    /// What it's about: "node:12", "lora", "radio", "roc", "push",
    /// "meos:poll", "meos:rejected", "meos:unfetched". The page colours a
    /// node card from its "node:<addr>" problem.
    pub key: String,
    /// One plain sentence for the banner.
    pub message: String,
}

/// Seconds. Defaults from the design; each can be overridden by env.
#[derive(Debug, Clone)]
pub struct Thresholds {
    pub node_warn: u64,
    pub node_alarm: u64,
    pub never_heard_grace: u64,
    pub push_warn: u64,
    pub push_alarm: u64,
    pub meos_poll_warn: u64,
    pub meos_poll_alarm: u64,
    pub reject_window: u64,
    pub unfetched_warn: u64,
    pub unfetched_alarm: u64,
    /// °C. The Pi slows itself down at 85.
    pub base_temp_warn: f64,
    pub base_temp_alarm: f64,
    /// °C, the ESP32's chip (runs warmer than the air).
    pub chip_temp_warn: i64,
    pub chip_temp_alarm: i64,
    /// °C. Li-ion cells are rated for discharge up to about 60.
    pub battery_temp_warn: i64,
    pub battery_temp_alarm: i64,
    /// Seconds an SI master's clock may be off before it's a warning.
    pub si_clock_warn_s: i64,
    /// Seconds since a gateway's last sync.
    pub gateway_warn: u64,
    pub gateway_alarm: u64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            node_warn: 150,
            node_alarm: 300,
            never_heard_grace: 300,
            push_warn: 15,
            push_alarm: 60,
            meos_poll_warn: 45,
            meos_poll_alarm: 120,
            reject_window: 120,
            unfetched_warn: 30,
            unfetched_alarm: 90,
            base_temp_warn: 75.0,
            base_temp_alarm: 82.0,
            chip_temp_warn: 70,
            chip_temp_alarm: 80,
            battery_temp_warn: 45,
            battery_temp_alarm: 55,
            si_clock_warn_s: 120,
            gateway_warn: 30,
            gateway_alarm: 120,
        }
    }
}

/// "45 s" under two minutes, then whole minutes ("6 min").
pub fn duration(secs: u64) -> String {
    if secs < 120 {
        format!("{secs} s")
    } else {
        format!("{} min", secs / 60)
    }
}

/// Warn above `warn`, alarm above `alarm`, nothing otherwise.
fn level_for(age: u64, warn: u64, alarm: u64) -> Option<Level> {
    if age > alarm {
        Some(Level::Alarm)
    } else if age > warn {
        Some(Level::Warn)
    } else {
        None
    }
}

fn level_for_i64(value: i64, warn: i64, alarm: i64) -> Option<Level> {
    if value > alarm {
        Some(Level::Alarm)
    } else if value > warn {
        Some(Level::Warn)
    } else {
        None
    }
}

/// Every current problem, alarms first. `Err` = that service didn't answer
/// the dashboard (the text is the error, not shown in the banner).
/// `roc` is `None` where no roc-server data is available at all (lora-tui):
/// the MeOS and competition-mismatch rules are skipped, and roc-server
/// reachability comes only from lora-server's own check.
/// A clock offset for people: "+45 s", "+2 min", "-1 h", "+3 h 12 min".
pub fn offset_text(seconds: i64) -> String {
    let sign = if seconds < 0 { "-" } else { "+" };
    let s = seconds.unsigned_abs();
    if s < 60 {
        format!("{sign}{s} s")
    } else if s < 3600 {
        format!("{sign}{} min", (s + 30) / 60)
    } else if (s / 60).is_multiple_of(60) {
        format!("{sign}{} h", s / 3600)
    } else {
        format!("{sign}{} h {} min", s / 3600, (s / 60) % 60)
    }
}

pub fn problems(lora: Result<&LoraStatus, &str>, roc: Option<Result<&RocStatus, &str>>, t: &Thresholds) -> Vec<Problem> {
    let mut out = Vec::new();
    let mut add = |level: Level, key: String, message: String| out.push(Problem { level, key, message });
    let mut roc_unreachable = matches!(roc, Some(Err(_)));

    match lora {
        // Without lora-server there's nothing to judge the nodes by — they
        // show as unknown on the page, never as silent.
        Err(_) => add(Level::Alarm, "lora".into(), "Server not answering".into()),
        Ok(lora) => {
            if lora.radio_ready == Some(false) {
                add(Level::Alarm, "radio".into(), "No LoRa gateway connected".into());
            }
            if let Some(temp) = lora.base_temp_c {
                let level = if temp > t.base_temp_alarm {
                    Some(Level::Alarm)
                } else if temp > t.base_temp_warn {
                    Some(Level::Warn)
                } else {
                    None
                };
                if let Some(level) = level {
                    add(level, "base-temp".into(), format!("Base station is hot: {:.0} °C", temp));
                }
            }
            if lora.roc_reachable == Some(false) {
                roc_unreachable = true;
            }
            let mut nodes: Vec<_> = lora.nodes.iter().collect();
            nodes.sort_by_key(|n| n.addr);
            for n in nodes {
                if let Some(age) = n.heard_secs_ago() {
                    if let Some(level) = level_for(age, t.node_warn, t.node_alarm) {
                        add(level, format!("node:{}", n.addr), format!("Node {} silent for {}", n.addr, duration(age)));
                    }
                }
            }
            // Temperatures — filed under the node's key, so its card shows it.
            let mut by_addr: Vec<_> = lora.nodes.iter().collect();
            by_addr.sort_by_key(|n| n.addr);
            for n in by_addr {
                if let Some(c) = n.chip_temp_c {
                    if let Some(level) = level_for_i64(c, t.chip_temp_warn, t.chip_temp_alarm) {
                        add(level, format!("node:{}", n.addr), format!("Node {} is hot: chip {c} °C", n.addr));
                    }
                }
                if let Some(b) = n.battery_temp_c {
                    if let Some(level) = level_for_i64(b, t.battery_temp_warn, t.battery_temp_alarm) {
                        add(level, format!("node:{}", n.addr), format!("Node {} battery is hot: {b} °C", n.addr));
                    }
                }
                if let Some(o) = n.si_clock_offset_s.filter(|o| o.abs() > t.si_clock_warn_s) {
                    add(
                        Level::Warn,
                        format!("node:{}", n.addr),
                        format!("Node {}: SI master clock off by {} — send Set SI clock", n.addr, offset_text(o)),
                    );
                }
            }
            for g in &lora.gateways {
                if let Some(level) = g.last_sync_secs_ago.and_then(|s| level_for(s, t.gateway_warn, t.gateway_alarm)) {
                    let s = g.last_sync_secs_ago.unwrap_or(0);
                    add(level, format!("gateway:{}", g.id), format!("Gateway {} hasn't synced for {s} s", g.id));
                }
            }
            let started = lora.started_secs_ago.unwrap_or(0);
            for &addr in &lora.expected_nodes {
                let heard = lora.nodes.iter().any(|n| n.addr == addr && n.heard_secs_ago().is_some());
                if !heard && started > t.never_heard_grace {
                    add(Level::Alarm, format!("node:{addr}"), format!("Node {addr} not heard since start"));
                }
            }
            if let Some(push) = &lora.push {
                if push.unsent > 0 {
                    if let Some(age) = push.oldest_unsent_secs_ago {
                        if let Some(level) = level_for(age, t.push_warn, t.push_alarm) {
                            add(level, "push".into(), format!("{} punch(es) waiting to reach roc-server for {}", push.unsent, duration(age)));
                        }
                    }
                }
            }
        }
    }

    if roc_unreachable {
        add(Level::Alarm, "roc".into(), "roc-server unreachable".into());
    }

    // lora-server tags every punch with its ID and roc-server rejects any
    // other, so a difference stops all punches.
    if let (Ok(LoraStatus { competition_id: Some(l), .. }), Some(Ok(RocStatus { competition_id: Some(r), .. }))) = (lora, roc) {
        if l != r {
            add(Level::Alarm, "competition".into(), format!("lora-server uses competition ID \"{l}\", roc-server \"{r}\""));
        }
    }

    // An older roc-server without MeOS data: nothing to judge, stay quiet.
    if let Some(Ok(roc @ RocStatus { meos: Some(meos), .. })) = roc {
        match meos.last_poll_secs_ago {
            None => add(Level::Alarm, "meos:poll".into(), "MeOS hasn't polled since the server started".into()),
            Some(age) => {
                if let Some(level) = level_for(age, t.meos_poll_warn, t.meos_poll_alarm) {
                    add(level, "meos:poll".into(), format!("MeOS hasn't polled for {}", duration(age)));
                }
            }
        }
        if let (Some(age), Some(got)) = (meos.last_rejected_secs_ago, &meos.last_rejected_competition_id) {
            if age <= t.reject_window {
                let want = roc.competition_id.as_deref().unwrap_or("?");
                add(
                    Level::Alarm,
                    "meos:rejected".into(),
                    format!("MeOS is polling with competition ID \"{got}\", expected \"{want}\""),
                );
            }
        }
        if let Some(store) = &roc.store {
            if let (Some(n), Some(age)) = (store.unfetched, store.oldest_unfetched_secs_ago) {
                if n > 0 {
                    if let Some(level) = level_for(age, t.unfetched_warn, t.unfetched_alarm) {
                        add(level, "meos:unfetched".into(), format!("MeOS hasn't fetched {n} punch(es) for {}", duration(age)));
                    }
                }
            }
        }
    }

    // Alarms first; stable, so each level keeps the order above.
    out.sort_by_key(|p| match p.level {
        Level::Alarm => 0,
        Level::Warn => 1,
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::*;

    fn t() -> Thresholds {
        Thresholds::default()
    }

    fn node(addr: u16, heard: u64) -> LoraNode {
        LoraNode { addr, last_heard_secs_ago: Some(heard), ..Default::default() }
    }

    fn lora_ok() -> LoraStatus {
        LoraStatus {
            radio_ready: Some(true),
            roc_reachable: Some(true),
            started_secs_ago: Some(10_000),
            push: Some(LoraPush::default()),
            ..Default::default()
        }
    }

    fn roc_ok() -> RocStatus {
        RocStatus {
            competition_id: Some("evt".into()),
            meos: Some(Meos { last_poll_secs_ago: Some(5), ..Default::default() }),
            store: Some(RocStore { unfetched: Some(0), oldest_unfetched_secs_ago: None }),
        }
    }

    fn keys(p: &[Problem]) -> Vec<(Level, String)> {
        p.iter().map(|p| (p.level, p.key.clone())).collect()
    }

    #[test]
    fn rules_without_roc_data_skips_roc_rules() {
        let mut lora = lora_ok();
        lora.competition_id = Some("anything".into());
        assert!(problems(Ok(&lora), None, &t()).is_empty(), "no MeOS or competition rules without roc data");
        lora.roc_reachable = Some(false);
        assert_eq!(keys(&problems(Ok(&lora), None, &t())), vec![(Level::Alarm, "roc".into())]);
        lora.roc_reachable = Some(true);
        lora.nodes = vec![node(12, 301)];
        assert_eq!(keys(&problems(Ok(&lora), None, &t())), vec![(Level::Alarm, "node:12".into())]);
    }

    #[test]
    fn rules_base_station_temperature() {
        let mut lora = lora_ok();
        lora.base_temp_c = Some(74.9);
        assert!(problems(Ok(&lora), None, &t()).is_empty());
        lora.base_temp_c = Some(76.0);
        assert_eq!(keys(&problems(Ok(&lora), None, &t())), vec![(Level::Warn, "base-temp".into())]);
        lora.base_temp_c = Some(83.4);
        let p = problems(Ok(&lora), None, &t());
        assert_eq!(keys(&p), vec![(Level::Alarm, "base-temp".into())]);
        assert_eq!(p[0].message, "Base station is hot: 83 °C");
    }

    #[test]
    fn rules_gateway_silent() {
        let mut lora = lora_ok();
        lora.gateways = vec![Gateway { id: 1, last_sync_secs_ago: Some(31) }];
        let p = problems(Ok(&lora), None, &t());
        assert_eq!(keys(&p), vec![(Level::Warn, "gateway:1".into())]);
        assert_eq!(p[0].message, "Gateway 1 hasn't synced for 31 s");
        lora.gateways[0].last_sync_secs_ago = Some(121);
        assert_eq!(keys(&problems(Ok(&lora), None, &t())), vec![(Level::Alarm, "gateway:1".into())]);
        lora.gateways[0].last_sync_secs_ago = Some(2);
        assert!(problems(Ok(&lora), None, &t()).is_empty());
    }

    #[test]
    fn offset_text_formats() {
        assert_eq!(offset_text(45), "+45 s");
        assert_eq!(offset_text(-3600), "-1 h");
        assert_eq!(offset_text(11520), "+3 h 12 min");
        assert_eq!(offset_text(121), "+2 min");
    }

    #[test]
    fn rules_si_clock_offset() {
        let mut lora = lora_ok();
        let mut n = node(10, 5);
        n.si_clock_offset_s = Some(121);
        lora.nodes = vec![n.clone()];
        let p = problems(Ok(&lora), None, &t());
        assert_eq!(keys(&p), vec![(Level::Warn, "node:10".into())]);
        assert_eq!(p[0].message, "Node 10: SI master clock off by +2 min — send Set SI clock");
        n.si_clock_offset_s = Some(-120);
        lora.nodes = vec![n];
        assert!(problems(Ok(&lora), None, &t()).is_empty());
    }

    #[test]
    fn rules_node_chip_and_battery_temperature() {
        let mut lora = lora_ok();
        let mut n = node(10, 5);
        n.chip_temp_c = Some(71);
        lora.nodes = vec![n.clone()];
        let p = problems(Ok(&lora), None, &t());
        assert_eq!(keys(&p), vec![(Level::Warn, "node:10".into())]);
        assert_eq!(p[0].message, "Node 10 is hot: chip 71 °C");
        n.chip_temp_c = Some(40);
        n.battery_temp_c = Some(56);
        lora.nodes = vec![n];
        let p = problems(Ok(&lora), None, &t());
        assert_eq!(keys(&p), vec![(Level::Alarm, "node:10".into())]);
        assert_eq!(p[0].message, "Node 10 battery is hot: 56 °C");
    }

    #[test]
    fn all_ok_is_empty() {
        assert!(problems(Ok(&lora_ok()), Some(Ok(&roc_ok())), &t()).is_empty());
    }

    #[test]
    fn rules_node_silent_warn_and_alarm() {
        let mut lora = lora_ok();
        lora.nodes = vec![node(10, 149), node(11, 151), node(12, 301)];
        let p = problems(Ok(&lora), Some(Ok(&roc_ok())), &t());
        assert_eq!(keys(&p), vec![(Level::Alarm, "node:12".into()), (Level::Warn, "node:11".into())]);
        assert_eq!(p[0].message, "Node 12 silent for 5 min");
    }

    #[test]
    fn rules_expected_never_heard_after_grace() {
        let mut lora = lora_ok();
        lora.expected_nodes = vec![14];
        lora.started_secs_ago = Some(299);
        assert!(problems(Ok(&lora), Some(Ok(&roc_ok())), &t()).is_empty());
        lora.started_secs_ago = Some(301);
        let p = problems(Ok(&lora), Some(Ok(&roc_ok())), &t());
        assert_eq!(keys(&p), vec![(Level::Alarm, "node:14".into())]);
        assert_eq!(p[0].message, "Node 14 not heard since start");
    }

    #[test]
    fn rules_unexpected_heard_node_never_alarms_for_that() {
        let mut lora = lora_ok();
        lora.expected_nodes = vec![10];
        lora.nodes = vec![node(10, 5), node(99, 5)];
        assert!(problems(Ok(&lora), Some(Ok(&roc_ok())), &t()).is_empty());
    }

    #[test]
    fn rules_lora_down_marks_nodes_unknown_not_silent() {
        let p = problems(Err("connection refused"), Some(Ok(&roc_ok())), &t());
        assert_eq!(keys(&p), vec![(Level::Alarm, "lora".into())]);
        assert_eq!(p[0].message, "Server not answering");
    }

    #[test]
    fn rules_radio_not_ready() {
        let mut lora = lora_ok();
        lora.radio_ready = Some(false);
        let p = problems(Ok(&lora), Some(Ok(&roc_ok())), &t());
        assert_eq!(keys(&p), vec![(Level::Alarm, "radio".into())]);
        assert_eq!(p[0].message, "No LoRa gateway connected");
    }

    #[test]
    fn rules_roc_unreachable() {
        let p = problems(Ok(&lora_ok()), Some(Err("timeout")), &t());
        assert_eq!(keys(&p), vec![(Level::Alarm, "roc".into())]);
        assert_eq!(p[0].message, "roc-server unreachable");
        let mut lora = lora_ok();
        lora.roc_reachable = Some(false);
        let p = problems(Ok(&lora), Some(Ok(&roc_ok())), &t());
        assert_eq!(keys(&p), vec![(Level::Alarm, "roc".into())], "reported once, from lora-server's view");
    }

    #[test]
    fn rules_push_backlog() {
        let mut lora = lora_ok();
        lora.push = Some(LoraPush { unsent: 3, oldest_unsent_secs_ago: Some(14) });
        assert!(problems(Ok(&lora), Some(Ok(&roc_ok())), &t()).is_empty());
        lora.push = Some(LoraPush { unsent: 3, oldest_unsent_secs_ago: Some(16) });
        assert_eq!(keys(&problems(Ok(&lora), Some(Ok(&roc_ok())), &t())), vec![(Level::Warn, "push".into())]);
        lora.push = Some(LoraPush { unsent: 3, oldest_unsent_secs_ago: Some(61) });
        let p = problems(Ok(&lora), Some(Ok(&roc_ok())), &t());
        assert_eq!(keys(&p), vec![(Level::Alarm, "push".into())]);
        assert_eq!(p[0].message, "3 punch(es) waiting to reach roc-server for 61 s");
    }

    #[test]
    fn rules_meos_never_polled() {
        let mut roc = roc_ok();
        roc.meos = Some(Meos::default());
        roc.store = Some(RocStore::default());
        let p = problems(Ok(&lora_ok()), Some(Ok(&roc)), &t());
        assert_eq!(keys(&p), vec![(Level::Alarm, "meos:poll".into())]);
        assert_eq!(p[0].message, "MeOS hasn't polled since the server started");
    }

    #[test]
    fn rules_meos_poll_age() {
        let mut roc = roc_ok();
        roc.meos = Some(Meos { last_poll_secs_ago: Some(46), ..Default::default() });
        assert_eq!(keys(&problems(Ok(&lora_ok()), Some(Ok(&roc)), &t())), vec![(Level::Warn, "meos:poll".into())]);
        roc.meos = Some(Meos { last_poll_secs_ago: Some(360), ..Default::default() });
        let p = problems(Ok(&lora_ok()), Some(Ok(&roc)), &t());
        assert_eq!(keys(&p), vec![(Level::Alarm, "meos:poll".into())]);
        assert_eq!(p[0].message, "MeOS hasn't polled for 6 min");
    }

    #[test]
    fn rules_meos_rejected_within_window() {
        let mut roc = roc_ok();
        roc.meos = Some(Meos {
            last_poll_secs_ago: Some(5),
            last_rejected_secs_ago: Some(119),
            last_rejected_competition_id: Some("abc".into()),
        });
        let p = problems(Ok(&lora_ok()), Some(Ok(&roc)), &t());
        assert_eq!(keys(&p), vec![(Level::Alarm, "meos:rejected".into())]);
        assert_eq!(p[0].message, "MeOS is polling with competition ID \"abc\", expected \"evt\"");
        roc.meos.as_mut().unwrap().last_rejected_secs_ago = Some(121);
        assert!(problems(Ok(&lora_ok()), Some(Ok(&roc)), &t()).is_empty());
    }

    #[test]
    fn rules_unfetched() {
        let mut roc = roc_ok();
        roc.store = Some(RocStore { unfetched: Some(3), oldest_unfetched_secs_ago: Some(31) });
        assert_eq!(keys(&problems(Ok(&lora_ok()), Some(Ok(&roc)), &t())), vec![(Level::Warn, "meos:unfetched".into())]);
        roc.store = Some(RocStore { unfetched: Some(3), oldest_unfetched_secs_ago: Some(130) });
        let p = problems(Ok(&lora_ok()), Some(Ok(&roc)), &t());
        assert_eq!(keys(&p), vec![(Level::Alarm, "meos:unfetched".into())]);
        assert_eq!(p[0].message, "MeOS hasn't fetched 3 punch(es) for 2 min");
    }

    #[test]
    fn rules_competition_ids_differ() {
        let mut lora = lora_ok();
        lora.competition_id = Some("evt".into());
        assert!(problems(Ok(&lora), Some(Ok(&roc_ok())), &t()).is_empty());
        lora.competition_id = Some("10".into());
        let p = problems(Ok(&lora), Some(Ok(&roc_ok())), &t());
        assert_eq!(keys(&p), vec![(Level::Alarm, "competition".into())]);
        assert_eq!(p[0].message, "lora-server uses competition ID \"10\", roc-server \"evt\"");
        // Unknown on either side (older version): quiet.
        lora.competition_id = None;
        assert!(problems(Ok(&lora), Some(Ok(&roc_ok())), &t()).is_empty());
    }

    #[test]
    fn rules_old_roc_without_meos_data_is_quiet() {
        let roc = RocStatus { competition_id: None, meos: None, store: None };
        assert!(problems(Ok(&lora_ok()), Some(Ok(&roc)), &t()).is_empty());
    }

    #[test]
    fn rules_unfetched_none_is_not_a_problem() {
        let mut roc = roc_ok();
        roc.store = Some(RocStore { unfetched: None, oldest_unfetched_secs_ago: Some(1000) });
        assert!(problems(Ok(&lora_ok()), Some(Ok(&roc)), &t()).is_empty());
    }

    #[test]
    fn rules_sorted_alarm_first() {
        let mut lora = lora_ok();
        lora.nodes = vec![node(11, 151), node(12, 301)];
        lora.radio_ready = Some(false);
        let p = problems(Ok(&lora), Some(Ok(&roc_ok())), &t());
        let levels: Vec<Level> = p.iter().map(|p| p.level).collect();
        assert_eq!(levels, vec![Level::Alarm, Level::Alarm, Level::Warn]);
    }

    #[test]
    fn duration_formatting() {
        assert_eq!(duration(45), "45 s");
        assert_eq!(duration(119), "119 s");
        assert_eq!(duration(120), "2 min");
        assert_eq!(duration(360), "6 min");
    }
}
