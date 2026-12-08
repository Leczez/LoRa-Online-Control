// lora-server/src/tui_view.rs
//
// What lora-tui shows, worked out from lora-server's /status.json as plain
// data (no terminal), so it can be tested: the status line with problems
// (same rules as the competition monitor, via monitor-rules, without the
// MeOS ones), the node table, a node's details, and the commands that
// configure lora-server.

use monitor_rules::rules::{problems, Level, Thresholds};
use serde_json::Value;
use std::time::Instant;

/// The two lines at the top of lora-tui.
#[derive(Debug, Clone, PartialEq)]
pub struct StatusLine {
    pub summary: String,
    pub problems: Vec<(Level, String)>,
    /// Seconds since the last good /status.json, when that's over 3 s.
    pub disconnected: Option<u64>,
}

pub fn status_line(snap: Option<&(Value, Instant)>, now: Instant) -> StatusLine {
    let Some((v, at)) = snap else {
        return StatusLine {
            summary: "radio attached directly — the status view needs lora-tui attached to lora-server".into(),
            problems: Vec::new(),
            disconnected: None,
        };
    };
    let tick = |b: Option<bool>| match b {
        Some(true) => "✓",
        Some(false) => "✗",
        None => "?",
    };
    let summary = format!(
        "lora-server {}  radio {}  roc-server {}  competition {}  waiting {}",
        v["own_addr"].as_u64().map_or("?".to_string(), |a| a.to_string()),
        tick(v["radio_ready"].as_bool()),
        tick(v["roc_reachable"].as_bool()),
        v["competition_id"].as_str().unwrap_or("?"),
        v["push"]["unsent"].as_u64().unwrap_or(0),
    );
    let age = now.saturating_duration_since(*at).as_secs();
    let summary = match v["base_temp_c"].as_f64() {
        Some(t) => format!("{summary}  temp {t:.0} °C"),
        None => summary,
    };
    StatusLine {
        summary,
        problems: node_problems(v).into_iter().map(|p| (p.level, p.message)).collect(),
        disconnected: (age > 3).then_some(age),
    }
}

/// The competition monitor's rules over lora-server's data only.
fn node_problems(v: &Value) -> Vec<monitor_rules::rules::Problem> {
    match serde_json::from_value::<monitor_rules::status::LoraStatus>(v.clone()) {
        Ok(lora) => problems(Ok(&lora), None, &Thresholds::default()),
        Err(_) => Vec::new(),
    }
}

/// "41 °C" (chip), "41/29 °C" (chip/battery), "-/29 °C" (battery only).
fn temp_cell(chip: Option<i64>, battery: Option<i64>) -> Option<String> {
    match (chip, battery) {
        (None, None) => None,
        (Some(c), None) => Some(format!("{c} °C")),
        (c, Some(b)) => Some(format!("{}/{b} °C", c.map_or("-".to_string(), |c| c.to_string()))),
    }
}

/// "12 s", "6 min", "2 h"
fn short_age(secs: u64) -> String {
    if secs < 120 {
        format!("{secs} s")
    } else if secs < 7200 {
        format!("{} min", secs / 60)
    } else {
        format!("{} h", secs / 3600)
    }
}

fn ago(secs: u64) -> String {
    format!("{} ago", short_age(secs))
}

fn up(secs: u64) -> String {
    if secs < 3600 {
        format!("{} min", secs / 60)
    } else {
        format!("{} h {} min", secs / 3600, secs / 60 % 60)
    }
}

/// One row of lora-tui's node table.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeRow {
    pub addr: u16,
    /// Worst problem for this node; None = fine.
    pub level: Option<Level>,
    /// Node, Last heartbeat, Signal, Batt, SI, Temp, Punches, Version, Test punch
    pub cells: [String; 9],
}

pub const NODE_COLUMNS: [&str; 9] =
    ["Node", "Last heartbeat", "Signal", "Batt", "SI", "Temp", "Punches", "Version", "Test punch"];

/// Expected nodes plus every node heard, worst first, then by address.
pub fn node_rows(v: &Value) -> Vec<NodeRow> {
    let probs = node_problems(v);
    let nodes: Vec<&Value> = v["nodes"].as_array().map(|a| a.iter().collect()).unwrap_or_default();
    let mut addrs: Vec<u16> = nodes.iter().filter_map(|n| n["addr"].as_u64()).map(|a| a as u16).collect();
    for e in v["expected_nodes"].as_array().into_iter().flatten().filter_map(|a| a.as_u64()) {
        if !addrs.contains(&(e as u16)) {
            addrs.push(e as u16);
        }
    }
    let test_punches = v["node_test_punches"].as_array().cloned().unwrap_or_default();
    let mut rows: Vec<NodeRow> = addrs
        .into_iter()
        .map(|addr| {
            let key = format!("node:{addr}");
            let level = probs.iter().filter(|p| p.key == key).map(|p| p.level).max_by_key(|l| matches!(l, Level::Alarm));
            let n = nodes.iter().find(|n| n["addr"].as_u64() == Some(addr as u64));
            let tp = test_punches.iter().find(|t| t["addr"].as_u64() == Some(addr as u64));
            let cell = |f: &dyn Fn(&Value) -> Option<String>| n.and_then(|n| f(n)).unwrap_or_default();
            NodeRow {
                addr,
                level,
                cells: [
                    addr.to_string(),
                    n.and_then(|n| n["last_heartbeat_secs_ago"].as_u64()).map_or("never".to_string(), short_age),
                    cell(&|n| n["last_rssi"].as_i64().map(|r| format!("{r} dBm"))),
                    cell(&|n| n["battery_pct"].as_u64().map(|b| format!("{b}%"))),
                    cell(&|n| n["si_present"].as_bool().map(|s| if s { "✓" } else { "✗" }.to_string())),
                    cell(&|n| temp_cell(n["chip_temp_c"].as_i64(), n["battery_temp_c"].as_i64())),
                    cell(&|n| n["punch_count"].as_u64().map(|c| c.to_string())),
                    cell(&|n| n["version"].as_str().map(str::to_string)),
                    tp.and_then(|t| t["state"].as_str()).unwrap_or("").to_string(),
                ],
            }
        })
        .collect();
    let rank = |l: &Option<Level>| match l {
        Some(Level::Alarm) => 0,
        Some(Level::Warn) => 1,
        None => 2,
    };
    rows.sort_by_key(|r| (rank(&r.level), r.addr));
    rows
}

/// How a piece of text should be coloured; lora-tui maps these to colours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Good,
    Warn,
    Bad,
    /// Secondary or missing information.
    Dim,
    Plain,
}

impl Tone {
    pub fn of(level: Option<Level>) -> Tone {
        match level {
            Some(Level::Alarm) => Tone::Bad,
            Some(Level::Warn) => Tone::Warn,
            None => Tone::Good,
        }
    }
}

/// Signal strength: above -90 dBm comfortable, down to -110 marginal.
pub fn rssi_tone(dbm: i64) -> Tone {
    if dbm > -90 {
        Tone::Good
    } else if dbm >= -110 {
        Tone::Warn
    } else {
        Tone::Bad
    }
}

/// Battery: from 50 % fine, below 20 % low.
pub fn battery_tone(pct: u64) -> Tone {
    if pct >= 50 {
        Tone::Good
    } else if pct >= 20 {
        Tone::Warn
    } else {
        Tone::Bad
    }
}

/// The tone of column `col` (see NODE_COLUMNS) in `row`.
pub fn cell_tone(row: &NodeRow, col: usize) -> Tone {
    let text = row.cells[col].as_str();
    if text.is_empty() {
        return Tone::Dim;
    }
    match col {
        0 => Tone::of(row.level),
        1 if text == "never" && row.level.is_none() => Tone::Dim,
        1 => Tone::of(row.level),
        2 => text.trim_end_matches(" dBm").parse().map_or(Tone::Plain, rssi_tone),
        3 => text.trim_end_matches('%').parse().map_or(Tone::Plain, battery_tone),
        4 => if text == "✓" { Tone::Good } else { Tone::Bad },
        5 => temp_tone(text),
        7 => Tone::Dim,
        8 => match text {
            "received" => Tone::Good,
            "failed" => Tone::Bad,
            _ => Tone::Warn,
        },
        _ => Tone::Plain,
    }
}

/// The Temp cell's tone: the worse of chip and battery against the
/// competition monitor's thresholds.
fn temp_tone(text: &str) -> Tone {
    let t = Thresholds::default();
    let mut parts = text.trim_end_matches(" °C").split('/');
    let (chip, battery) = match (parts.next(), parts.next()) {
        (Some(c), Some(b)) => (c.parse::<i64>().ok(), b.parse::<i64>().ok()),
        (Some(c), None) => (c.parse::<i64>().ok(), None),
        _ => (None, None),
    };
    let rank = |v: Option<i64>, warn: i64, alarm: i64| match v {
        Some(v) if v > alarm => 2,
        Some(v) if v > warn => 1,
        _ => 0,
    };
    match rank(chip, t.chip_temp_warn, t.chip_temp_alarm).max(rank(battery, t.battery_temp_warn, t.battery_temp_alarm)) {
        2 => Tone::Bad,
        1 => Tone::Warn,
        _ => Tone::Good,
    }
}

/// The tone of one details line.
pub fn detail_tone(line: &str) -> Tone {
    if line.starts_with("SI clock") {
        return if line.starts_with("SI clock: off") || line.contains(": failed") || line.contains("no answer") {
            Tone::Bad
        } else if line.contains("not synced") || line.contains("no SI master") || line.contains("requested") {
            Tone::Warn
        } else {
            Tone::Good
        };
    }
    if line.starts_with("update ") {
        return if line.contains("failed") || line.contains("rolled back") || line.contains("no answer") {
            Tone::Bad
        } else if line.contains("updated to") || line.contains("up to date") {
            Tone::Good
        } else {
            Tone::Warn
        };
    }
    if line.contains("no answer") {
        Tone::Bad
    } else if line.contains("waiting") || line.contains("requested") || line.contains("restarting") {
        Tone::Warn
    } else if line.starts_with("ping ") || line.contains("done, node is back") {
        Tone::Good
    } else {
        Tone::Plain
    }
}

/// Text lines for the selected node's details pane.
pub fn node_details(v: &Value, addr: u16) -> Vec<String> {
    let Some(n) = v["nodes"].as_array().and_then(|a| a.iter().find(|n| n["addr"].as_u64() == Some(addr as u64))) else {
        return vec![format!("node {addr} hasn't been heard since lora-server started")];
    };
    let mut out = Vec::new();
    let temps: Vec<String> = [("chip", n["chip_temp_c"].as_i64()), ("battery", n["battery_temp_c"].as_i64())]
        .iter()
        .filter_map(|(what, t)| t.map(|t| format!("{what} {t} °C")))
        .collect();
    if !temps.is_empty() {
        out.push(format!("temperature: {}", temps.join(", ")));
    }
    if let Some(c) = n["config"].as_object() {
        let f = &c["fields"];
        let num = |k: &str| f[k].as_str().and_then(|s| s.parse::<f64>().ok()).unwrap_or(f64::NAN);
        out.push(format!(
            "config {}: {:.2} MHz SF{} BW{} CR4/{} sync 0x{:x} {} dBm, heartbeat {} s, sends to {}{}",
            ago(c["secs_ago"].as_u64().unwrap_or(0)),
            num("freq_hz") / 1e6,
            num("sf"),
            num("bw_hz") / 1000.0,
            num("cr"),
            num("sync_word") as u64,
            num("tx_power_dbm"),
            num("hb_interval"),
            num("dest"),
            f["board"]
                .as_str()
                .map(|id| format!(", board {}", crate::firmware::board_name(id).unwrap_or(id)))
                .unwrap_or_default(),
        ));
    }
    if let Some(st) = n["status"].as_object() {
        out.push(format!(
            "status {}: {} punch(es) held, up {}",
            ago(st["secs_ago"].as_u64().unwrap_or(0)),
            st["queue"].as_u64().unwrap_or(0),
            up(st["uptime_s"].as_u64().unwrap_or(0)),
        ));
    }
    for p in n["pings"].as_array().into_iter().flatten() {
        let path: Vec<u64> = p["path"].as_array().into_iter().flatten().filter_map(|a| a.as_u64()).collect();
        let route = path.iter().map(|a| a.to_string()).collect::<Vec<_>>().join("→");
        let text = match p["state"].as_str() {
            Some("answered") => {
                let hops = path.len().saturating_sub(1);
                let r: Vec<String> = p["rssis"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|x| x.as_i64().map_or("?".to_string(), |v| v.to_string()))
                    .collect();
                let (out_r, back) = r.split_at(hops.min(r.len()));
                format!("{} / {} dBm, {:.1} s", out_r.join(", "), back.join(", "), p["rtt_ms"].as_u64().unwrap_or(0) as f64 / 1000.0)
            }
            Some("pending") => "waiting…".to_string(),
            _ => "no answer".to_string(),
        };
        out.push(format!("ping {route}: {text}"));
    }
    if let Some(r) = n["reboot"].as_object() {
        let label = match r["state"].as_str() {
            Some("requested") => "requested",
            Some("acked") => "acknowledged, restarting",
            Some("rebooted") => "done, node is back",
            _ => "no answer",
        };
        out.push(format!("reboot {}: {}", ago(r["secs_ago"].as_u64().unwrap_or(0)), label));
    }
    if let Some(o) = n["si_clock_offset_s"].as_i64() {
        out.push(if o.abs() > 120 {
            format!("SI clock: off by {}", monitor_rules::rules::offset_text(o))
        } else {
            format!("SI clock: in sync ({})", monitor_rules::rules::offset_text(o))
        });
    }
    if let Some(c) = n["si_clock_set"].as_object() {
        let label = match c["state"].as_str() {
            Some("requested") => "requested".to_string(),
            Some("acked") => "acknowledged, setting".to_string(),
            Some("ok") => "ok".to_string(),
            Some("notsynced") => "node clock not synced yet".to_string(),
            Some("nomaster") => "no SI master connected".to_string(),
            Some("failed") => "failed".to_string(),
            _ => "no answer".to_string(),
        };
        out.push(format!("SI clock set {}: {}", ago(c["secs_ago"].as_u64().unwrap_or(0)), label));
    }
    if let Some(u) = n["update"].as_object() {
        let target = u["target_version"].as_str().unwrap_or("?");
        let detail = u["detail"].as_str().unwrap_or("?");
        let label = match u["state"].as_str() {
            Some("requested") => "requested".to_string(),
            Some("acked") => "acknowledged, starting".to_string(),
            Some("checking") => "checking for a new version".to_string(),
            Some("downloading") => format!("downloading {target}"),
            Some("updated") => format!("updated to {target}"),
            Some("uptodate") => format!("already up to date ({detail})"),
            Some("rolled_back") => format!("rolled back, {target} didn't start"),
            Some("failed") => format!("failed ({detail})"),
            _ => "no answer".to_string(),
        };
        out.push(format!("update {}: {}", ago(u["secs_ago"].as_u64().unwrap_or(0)), label));
    }
    if out.is_empty() {
        out.push("no config, status or pings yet (keys: c s p u)".to_string());
    }
    out
}

/// lora-tui commands that configure lora-server or query nodes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TuiCommand {
    Expected(String),
    TestCard(String),
    NodeTestPunch { addr: u16, station: Option<u8> },
    TestPunch { card: u32, station: u8, time_s: u32 },
    AskConfig(u16),
    AskStatus(u16),
    Ping { target: u16, via: Vec<u16> },
    Reboot(u16),
    /// This base station's transmit power (dBm, 2-20).
    BasePower(u8),
    /// Set the SI master's clock on a node (`None` = every known node).
    SetTime(Option<u16>),
    /// Firmware update over Wi-Fi; `target: None` = every known node.
    Update { target: Option<u16>, force: bool },
}

impl TuiCommand {
    /// lora-server's route and form for this command.
    pub fn route_and_form(&self) -> (&'static str, Vec<(&'static str, String)>) {
        match self {
            TuiCommand::Expected(v) => ("/setexpectednodes", vec![("expected_nodes", v.clone())]),
            TuiCommand::TestCard(v) => ("/settestcard", vec![("test_card_id", v.clone())]),
            TuiCommand::NodeTestPunch { addr, station } => {
                let mut f = vec![("addr", addr.to_string())];
                if let Some(s) = station {
                    f.push(("station", s.to_string()));
                }
                ("/nodetestpunch", f)
            }
            TuiCommand::TestPunch { card, station, time_s } => (
                "/testpunch",
                vec![("card_id", card.to_string()), ("station", station.to_string()), ("time_s", time_s.to_string())],
            ),
            TuiCommand::AskConfig(a) => ("/askconfig", vec![("addr", a.to_string())]),
            TuiCommand::AskStatus(a) => ("/askstatus", vec![("addr", a.to_string())]),
            TuiCommand::Ping { target, via } => {
                let path: Vec<String> = via.iter().chain(std::iter::once(target)).map(|a| a.to_string()).collect();
                ("/ping", vec![("path", path.join(","))])
            }
            TuiCommand::Reboot(a) => ("/reboot", vec![("addr", a.to_string())]),
            TuiCommand::BasePower(dbm) => ("/setbasepower", vec![("tx_power_dbm", dbm.to_string())]),
            TuiCommand::SetTime(target) => ("/settime", vec![("addr", target.map_or("all".to_string(), |a| a.to_string()))]),
            TuiCommand::Update { target, force } => {
                let mut f = vec![("addr", target.map_or("all".to_string(), |a| a.to_string()))];
                if *force {
                    f.push(("force", "1".to_string()));
                }
                ("/update", f)
            }
        }
    }
}

fn addr(s: Option<&str>, what: &str) -> Result<u16, String> {
    let s = s.ok_or_else(|| format!("{what} needs a node address"))?;
    s.parse().map_err(|_| format!("not a node address: {s}"))
}

/// Parses one of the commands above. None = not one of them (the existing
/// lora-tui commands handle it); Some(Err) = one of them, typed wrong.
pub fn parse_command(line: &str) -> Option<Result<TuiCommand, String>> {
    let line = line.trim();
    let (cmd, rest) = line.split_once(' ').map_or((line, ""), |(c, r)| (c, r.trim()));
    let mut words = rest.split_whitespace();
    Some(match cmd {
        "/expected" => Ok(TuiCommand::Expected(rest.to_string())),
        "/testcard" => Ok(TuiCommand::TestCard(rest.to_string())),
        "/nodetestpunch" => (|| {
            let a = addr(words.next(), "/nodetestpunch")?;
            let station = match words.next() {
                Some(s) => Some(s.parse().map_err(|_| format!("control code must be 0-255: {s}"))?),
                None => None,
            };
            Ok(TuiCommand::NodeTestPunch { addr: a, station })
        })(),
        "/testpunch" => (|| {
            let usage = "usage: /testpunch <card> <control> <HH:MM:SS or seconds>";
            let card = words.next().and_then(|c| c.parse().ok()).ok_or(usage)?;
            let station = words.next().and_then(|c| c.parse().ok()).ok_or(usage)?;
            let t = words.next().ok_or(usage)?;
            let time_s = if t.contains(':') { crate::web::parse_hms(t) } else { t.parse().ok().filter(|v| *v < 86_400) }
                .ok_or_else(|| format!("not a time of day: {t}"))?;
            Ok(TuiCommand::TestPunch { card, station, time_s })
        })(),
        "/askconfig" => addr(words.next(), "/askconfig").map(TuiCommand::AskConfig),
        "/askstatus" => addr(words.next(), "/askstatus").map(TuiCommand::AskStatus),
        "/reboot" => addr(words.next(), "/reboot").map(TuiCommand::Reboot),
        "/settime" => match words.next() {
            Some("all") => Ok(TuiCommand::SetTime(None)),
            other => addr(other, "/settime").map(|a| TuiCommand::SetTime(Some(a))),
        },
        "/basepower" => crate::settings::parse_base_power(words.next().unwrap_or("")).map(TuiCommand::BasePower),
        "/update" => (|| {
            let usage = "usage: /update <node|all> [force]";
            let target = match words.next() {
                Some("all") => None,
                other => Some(addr(other, "/update")?),
            };
            let force = match (words.next(), words.next()) {
                (None, _) => false,
                (Some("force"), None) => true,
                _ => return Err(usage.to_string()),
            };
            Ok(TuiCommand::Update { target, force })
        })(),
        "/ping" => (|| {
            let target = addr(words.next(), "/ping")?;
            let via: Vec<u16> = match (words.next(), words.next()) {
                (None, _) => Vec::new(),
                (Some("via"), Some(list)) => list
                    .split(',')
                    .filter(|t| !t.is_empty())
                    .map(|t| t.parse().map_err(|_| format!("not a node address: {t}")))
                    .collect::<Result<_, _>>()?,
                _ => return Err("usage: /ping <node> [via <a,b,…>]".to_string()),
            };
            if via.len() + 1 > crate::protocol::MAX_PING_PATH - 1 {
                return Err(format!("at most {} hops", crate::protocol::MAX_PING_PATH - 1));
            }
            Ok(TuiCommand::Ping { target, via })
        })(),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use monitor_rules::rules::Level;
    use serde_json::json;
    use std::time::{Duration, Instant};

    fn snap() -> serde_json::Value {
        json!({
            "own_addr": 1, "competition_id": "10", "radio_ready": true, "roc_reachable": true,
            "started_secs_ago": 4000, "expected_nodes": [10, 12, 14], "test_card_id": 511764,
            "push": {"unsent": 0},
            "nodes": [
                {"addr": 10, "last_heard_secs_ago": 12, "last_heartbeat_secs_ago": 12, "last_rssi": -72, "battery_pct": 83, "si_present": true,
                 "chip_temp_c": 41, "battery_temp_c": null,
                 "punch_count": 41, "version": "0.2.0+abc",
                 "config": {"secs_ago": 180, "fields": {"addr": "10", "dest": "1", "freq_hz": "433920000", "sf": "11",
                    "bw_hz": "125000", "cr": "5", "sync_word": "18", "tx_power_dbm": "10", "hb_interval": "60"}},
                 "status": {"secs_ago": 60, "queue": 0, "uptime_s": 11520},
                 "pings": [{"path": [1, 10, 12], "state": "answered", "rssis": [-72, -104, -101, -70], "rtt_ms": 6100, "secs_ago": 5},
                           {"path": [1, 10], "state": "no_answer", "rssis": [], "rtt_ms": null, "secs_ago": 50}],
                 "reboot": {"state": "rebooted", "secs_ago": 600}},
                {"addr": 12, "last_heard_secs_ago": 400, "last_heartbeat_secs_ago": 400, "last_rssi": -110, "battery_pct": 40, "si_present": false,
                 "punch_count": 12, "version": null, "config": null, "status": null, "pings": [], "reboot": null}
            ],
            "node_test_punches": [{"addr": 10, "state": "received"}]
        })
    }

    #[test]
    fn status_line_ok_and_problems() {
        let now = Instant::now();
        let s = status_line(Some(&(snap(), now)), now);
        assert_eq!(s.summary, "lora-server 1  radio ✓  roc-server ✓  competition 10  waiting 0");
        assert_eq!(
            s.problems,
            vec![(Level::Alarm, "Node 12 silent for 6 min".to_string()), (Level::Alarm, "Node 14 not heard since start".to_string())]
        );
        assert_eq!(s.disconnected, None);
    }

    #[test]
    fn status_line_reports_disconnected_with_age() {
        let fetched = Instant::now();
        let s = status_line(Some(&(snap(), fetched)), fetched + Duration::from_secs(10));
        assert_eq!(s.disconnected, Some(10));
        let none = status_line(None, Instant::now());
        assert!(none.summary.contains("attached"), "{}", none.summary);
    }

    #[test]
    fn node_rows_worst_first_include_expected() {
        let rows = node_rows(&snap());
        assert_eq!(rows.iter().map(|r| r.addr).collect::<Vec<_>>(), vec![12, 14, 10]);
        assert_eq!(rows[2].level, None);
        assert_eq!(rows[2].cells, [
            "10".to_string(), "12 s".into(), "-72 dBm".into(), "83%".into(), "✓".into(), "41 °C".into(), "41".into(), "0.2.0+abc".into(), "received".into()
        ]);
        assert_eq!(rows[1].cells[1], "never");
        assert_eq!(rows[0].level, Some(Level::Alarm));
    }

    fn node_with_update(update: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"nodes": [{"addr": 10, "chip_temp_c": null, "battery_temp_c": null, "config": null,
            "status": null, "pings": [], "reboot": null, "update": update}]})
    }

    #[test]
    fn config_line_names_the_board() {
        let v = serde_json::json!({"nodes": [{"addr": 10, "config": {"secs_ago": 5, "fields": {"addr": "10", "dest": "1",
            "freq_hz": "433920000", "sf": "11", "bw_hz": "125000", "cr": "5", "sync_word": "18", "tx_power_dbm": "10",
            "hb_interval": "60", "board": "2"}}, "status": null, "pings": [], "reboot": null, "update": null}]});
        let d = node_details(&v, 10);
        assert!(d.iter().any(|l| l.starts_with("config ") && l.ends_with(", board pcb-v1")), "{d:?}");
    }

    #[test]
    fn parse_settime_and_show_si_clock() {
        let p = |s: &str| parse_command(s).unwrap();
        assert_eq!(p("/settime 10"), Ok(TuiCommand::SetTime(Some(10))));
        assert_eq!(p("/settime all"), Ok(TuiCommand::SetTime(None)));
        assert!(p("/settime").is_err() && p("/settime x").is_err());
        assert_eq!(TuiCommand::SetTime(None).route_and_form(), ("/settime", vec![("addr", "all".to_string())]));
        let v = serde_json::json!({"nodes": [{"addr": 10, "config": null, "status": null, "pings": [], "reboot": null,
            "update": null, "si_clock_offset_s": 11520, "si_clock_set": {"state": "ok", "offset_s": 0, "secs_ago": 5}}]});
        let d = node_details(&v, 10);
        let off = d.iter().find(|l| l.starts_with("SI clock:")).expect("offset line");
        assert_eq!(off, "SI clock: off by +3 h 12 min");
        assert_eq!(detail_tone(off), Tone::Bad);
        assert!(d.iter().any(|l| l == "SI clock set 5 s ago: ok"), "{d:?}");
    }

    #[test]
    fn parse_base_power_command() {
        let p = |s: &str| parse_command(s).unwrap();
        assert_eq!(p("/basepower 14"), Ok(TuiCommand::BasePower(14)));
        assert_eq!(TuiCommand::BasePower(14).route_and_form(), ("/setbasepower", vec![("tx_power_dbm", "14".to_string())]));
        for bad in ["/basepower", "/basepower 25", "/basepower x"] {
            assert!(p(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn parse_update_commands() {
        use TuiCommand::Update;
        let p = |s: &str| parse_command(s).unwrap();
        assert_eq!(p("/update 10"), Ok(Update { target: Some(10), force: false }));
        assert_eq!(p("/update all force"), Ok(Update { target: None, force: true }));
        assert_eq!(p("/update 10 force"), Ok(Update { target: Some(10), force: true }));
        for bad in ["/update", "/update x", "/update 10 now", "/update 10 force extra"] {
            assert!(p(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn update_command_form() {
        assert_eq!(
            TuiCommand::Update { target: Some(10), force: true }.route_and_form(),
            ("/update", vec![("addr", "10".to_string()), ("force", "1".to_string())])
        );
        assert_eq!(TuiCommand::Update { target: None, force: false }.route_and_form(), ("/update", vec![("addr", "all".to_string())]));
    }

    #[test]
    fn node_details_shows_update() {
        let line = |u| node_details(&node_with_update(u), 10).into_iter().find(|l| l.starts_with("update ")).unwrap();
        let d = line(serde_json::json!({"state": "downloading", "detail": null, "target_version": "0.4.1+x", "secs_ago": 5}));
        assert_eq!(d, "update 5 s ago: downloading 0.4.1+x");
        assert_eq!(detail_tone(&d), Tone::Warn);
        let d = line(serde_json::json!({"state": "failed", "detail": "wifi", "target_version": null, "secs_ago": 5}));
        assert_eq!(d, "update 5 s ago: failed (wifi)");
        assert_eq!(detail_tone(&d), Tone::Bad);
        let d = line(serde_json::json!({"state": "rolled_back", "detail": null, "target_version": "0.4.1+x", "secs_ago": 5}));
        assert_eq!(detail_tone(&d), Tone::Bad);
        let d = line(serde_json::json!({"state": "updated", "detail": null, "target_version": "0.4.1+x", "secs_ago": 5}));
        assert_eq!(d, "update 5 s ago: updated to 0.4.1+x");
        assert_eq!(detail_tone(&d), Tone::Good);
        let d = line(serde_json::json!({"state": "uptodate", "detail": "0.4.0+y", "target_version": null, "secs_ago": 5}));
        assert_eq!(detail_tone(&d), Tone::Good);
    }

    #[test]
    fn node_details_formats_config_status_pings() {
        let d = node_details(&snap(), 10);
        assert_eq!(d[0], "temperature: chip 41 °C");
        let d = &d[1..];
        assert_eq!(d[0], "config 3 min ago: 433.92 MHz SF11 BW125 CR4/5 sync 0x12 10 dBm, heartbeat 60 s, sends to 1");
        assert_eq!(d[1], "status 60 s ago: 0 punch(es) held, up 3 h 12 min");
        assert_eq!(d[2], "ping 1→10→12: -72, -104 / -101, -70 dBm, 6.1 s");
        assert_eq!(d[3], "ping 1→10: no answer");
        assert_eq!(d[4], "reboot 10 min ago: done, node is back");
        assert_eq!(node_details(&snap(), 12), vec!["no config, status or pings yet (keys: c s p u)".to_string()]);
    }

    #[test]
    fn columns_say_last_heartbeat_and_signal_in_dbm() {
        assert_eq!(NODE_COLUMNS[1], "Last heartbeat");
        let mut s = snap();
        // Last HB is the last heartbeat, not a later punch.
        s["nodes"][0]["last_heartbeat_secs_ago"] = serde_json::json!(50);
        s["nodes"][0]["last_heard_secs_ago"] = serde_json::json!(5);
        let rows = node_rows(&s);
        let n10 = rows.iter().find(|r| r.addr == 10).unwrap();
        assert_eq!(n10.cells[1], "50 s");
        assert_eq!(n10.cells[2], "-72 dBm");
    }

    #[test]
    fn cell_tones_follow_meaning() {
        let rows = node_rows(&snap());
        let n10 = rows.iter().find(|r| r.addr == 10).unwrap();
        let n12 = rows.iter().find(|r| r.addr == 12).unwrap();
        let n14 = rows.iter().find(|r| r.addr == 14).unwrap();
        // Heard follows the node's problem level.
        assert_eq!(cell_tone(n10, 1), Tone::Good);
        assert_eq!(cell_tone(n12, 1), Tone::Bad);
        assert_eq!(cell_tone(n14, 1), Tone::Bad);
        // Signal: -72 good, -110 bad edge (worse than -110 is bad, -110 itself warn).
        assert_eq!(cell_tone(n10, 2), Tone::Good);
        assert_eq!(cell_tone(n12, 2), Tone::Warn);
        // Battery 83% good, 40% warn.
        assert_eq!(cell_tone(n10, 3), Tone::Good);
        assert_eq!(cell_tone(n12, 3), Tone::Warn);
        // SI.
        assert_eq!(cell_tone(n10, 4), Tone::Good);
        assert_eq!(cell_tone(n12, 4), Tone::Bad);
        // Version is quiet, test punch "received" is good, empty cells dim.
        assert_eq!(cell_tone(n10, 7), Tone::Dim);
        assert_eq!(cell_tone(n10, 8), Tone::Good);
        assert_eq!(cell_tone(n14, 2), Tone::Dim);
    }

    #[test]
    fn temperatures_in_table_status_and_details() {
        let mut s = snap();
        s["base_temp_c"] = serde_json::json!(45.1);
        s["nodes"][0]["battery_temp_c"] = serde_json::json!(29);
        let now = Instant::now();
        assert!(status_line(Some(&(s.clone(), now)), now).summary.ends_with("  temp 45 °C"));
        let rows = node_rows(&s);
        let n10 = rows.iter().find(|r| r.addr == 10).unwrap();
        assert_eq!(n10.cells[5], "41/29 °C");
        assert_eq!(cell_tone(n10, 5), Tone::Good);
        assert!(node_details(&s, 10).contains(&"temperature: chip 41 °C, battery 29 °C".to_string()));
        // Hot chip: the cell turns yellow at the warning threshold.
        s["nodes"][0]["chip_temp_c"] = serde_json::json!(72);
        let rows = node_rows(&s);
        assert_eq!(cell_tone(rows.iter().find(|r| r.addr == 10).unwrap(), 5), Tone::Warn);
    }

    #[test]
    fn rssi_and_battery_bands() {
        assert_eq!(rssi_tone(-89), Tone::Good);
        assert_eq!(rssi_tone(-90), Tone::Warn);
        assert_eq!(rssi_tone(-110), Tone::Warn);
        assert_eq!(rssi_tone(-111), Tone::Bad);
        assert_eq!(battery_tone(50), Tone::Good);
        assert_eq!(battery_tone(49), Tone::Warn);
        assert_eq!(battery_tone(19), Tone::Bad);
    }

    #[test]
    fn detail_tones() {
        assert_eq!(detail_tone("ping 1→10: no answer"), Tone::Bad);
        assert_eq!(detail_tone("reboot 1 min ago: no answer"), Tone::Bad);
        assert_eq!(detail_tone("ping 1→10: waiting…"), Tone::Warn);
        assert_eq!(detail_tone("ping 1→10: -72 / -70 dBm, 1.4 s"), Tone::Good);
        assert_eq!(detail_tone("config 3 min ago: 433.92 MHz"), Tone::Plain);
    }

    #[test]
    fn parse_command_all_forms() {
        use TuiCommand::*;
        let p = |s| parse_command(s).unwrap().unwrap();
        assert_eq!(p("/expected 10,11, 12"), Expected("10,11, 12".into()));
        assert_eq!(p("/expected"), Expected(String::new()));
        assert_eq!(p("/testcard 511764"), TestCard("511764".into()));
        assert_eq!(p("/nodetestpunch 10"), NodeTestPunch { addr: 10, station: None });
        assert_eq!(p("/nodetestpunch 10 31"), NodeTestPunch { addr: 10, station: Some(31) });
        assert_eq!(p("/testpunch 1 31 14:32:05"), TestPunch { card: 1, station: 31, time_s: 52325 });
        assert_eq!(p("/testpunch 1 31 100"), TestPunch { card: 1, station: 31, time_s: 100 });
        assert_eq!(p("/askconfig 10"), AskConfig(10));
        assert_eq!(p("/askstatus 10"), AskStatus(10));
        assert_eq!(p("/ping 12"), Ping { target: 12, via: vec![] });
        assert_eq!(p("/ping 12 via 10,11"), Ping { target: 12, via: vec![10, 11] });
        assert_eq!(p("/reboot 10"), Reboot(10));
        assert_eq!(p("/ping 12 via 10,11").route_and_form(), ("/ping", vec![("path", "10,11,12".to_string())]));
        assert_eq!(p("/nodetestpunch 10").route_and_form(), ("/nodetestpunch", vec![("addr", "10".to_string())]));
        assert_eq!(p("/testpunch 1 31 100").route_and_form().0, "/testpunch");
    }

    #[test]
    fn parse_command_errors_name_the_problem() {
        for bad in ["/ping x", "/reboot", "/ping 1 via 1,2,3,4,5", "/askconfig 70000", "/testpunch 1 31 25:00"] {
            assert!(parse_command(bad).unwrap().is_err(), "{bad} should be an error");
        }
        assert!(parse_command("/ping x").unwrap().unwrap_err().contains("x"));
    }

    #[test]
    fn parse_command_unknown_falls_through() {
        assert_eq!(parse_command("/dest 5"), None);
        assert_eq!(parse_command("hello"), None);
    }
}
