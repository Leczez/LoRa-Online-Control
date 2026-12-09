// dashboard/src/status.rs
//
// The parts of lora-server's and roc-server's /status.json the problem
// rules read. Every field is optional or defaulted, so a service running an
// older version (missing a field) still parses — the rule that needs the
// missing field just stays quiet.

use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct LoraStatus {
    pub competition_id: Option<String>,
    pub radio_ready: Option<bool>,
    pub roc_reachable: Option<bool>,
    pub nodes: Vec<LoraNode>,
    pub started_secs_ago: Option<u64>,
    pub push: Option<LoraPush>,
    pub expected_nodes: Vec<u16>,
    /// The base station's CPU temperature, °C.
    pub base_temp_c: Option<f64>,
    /// The LoRa gateways the server hears through.
    pub gateways: Vec<Gateway>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Gateway {
    pub id: u16,
    pub last_sync_secs_ago: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct LoraNode {
    pub addr: u16,
    pub last_heard_secs_ago: Option<u64>,
    pub last_heartbeat_secs_ago: Option<u64>,
    pub last_punch_secs_ago: Option<u64>,
    pub chip_temp_c: Option<i64>,
    pub battery_temp_c: Option<i64>,
    /// How far the node's SI master clock is off (s), when the node knows.
    pub si_clock_offset_s: Option<i64>,
}

impl LoraNode {
    /// Seconds since anything was heard from the node (older lora-server
    /// versions only report heartbeat/punch separately).
    pub fn heard_secs_ago(&self) -> Option<u64> {
        self.last_heard_secs_ago.or(match (self.last_heartbeat_secs_ago, self.last_punch_secs_ago) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        })
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct LoraPush {
    pub unsent: usize,
    pub oldest_unsent_secs_ago: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct RocStatus {
    pub competition_id: Option<String>,
    pub meos: Option<Meos>,
    pub store: Option<RocStore>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Meos {
    pub last_poll_secs_ago: Option<u64>,
    pub last_rejected_secs_ago: Option<u64>,
    pub last_rejected_competition_id: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct RocStore {
    pub unfetched: Option<usize>,
    pub oldest_unfetched_secs_ago: Option<u64>,
}
