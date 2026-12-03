// lora-server/src/daemon_state.rs
//
// In-process shared state for the daemon loop: a bounded packet log and a
// per-node health table, both readable from lora-server's own web server
// (web.rs) via GET /status.json — the browser dashboard's data source and
// lora-tui's only transport (see HttpRadio in backend.rs, which polls
// /status.json and tracks each entry's seq to reconstruct a live-only
// stream client-side). log_event() in backend.rs is the sole writer.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

const LOG_CAPACITY: usize = 200;

#[derive(Debug, Clone)]
pub struct LogEntry {
    /// Monotonically increasing, never reused even once the entry itself is
    /// evicted from `log` — lets a polling HTTP client (lora-tui's HttpRadio,
    /// see backend.rs) tell "new since last poll" apart from "same entry,
    /// just formatted with a fresher secs_ago", which comparing the `line`
    /// text alone can't do.
    pub seq: u64,
    pub at: SystemTime,
    pub line: String,
}

#[derive(Debug, Clone, Default)]
pub struct NodeStatus {
    pub last_heartbeat: Option<SystemTime>,
    pub battery_pct: Option<u8>,
    pub battery_mv: Option<u16>,
    /// Whether this node's most recent heartbeat that actually reported SI
    /// status said an SI master was connected. `None` means no heartbeat
    /// from this node has ever reported SI status at all (a relay with no
    /// SI-reader concept, or older firmware) — distinct from "reported not
    /// connected", which is `Some(false)`.
    pub si_present: Option<bool>,
    pub last_punch: Option<SystemTime>,
    pub last_rssi: Option<i16>,
    /// `<semver>+<git-sha>[.dirty]` this node last reported — either its
    /// unprompted boot announcement, or a reply to a version query (see
    /// protocol.rs's `Frame::VersionReport`). `None` until it's reported at
    /// least once this daemon run — not persisted, same as the rest of this
    /// struct.
    pub version: Option<String>,
    /// Total punch *packets* (CardReadouts) received from this node — by
    /// `origin`, not radio-layer sender, so a relayed punch still counts
    /// against the control point that actually read the card, not the
    /// relay that last touched it. One packet can bundle several station
    /// taps (see sportident::CardReadout::punches); this counts packets,
    /// same granularity as last_punch/last_rssi above, not individual
    /// station punches. Since this daemon process started — not persisted
    /// across restarts, same as the rest of this struct.
    pub punch_count: u64,
}

/// How far a node test punch has got. Only moves forward: Commanded ->
/// Acked -> Received, or Commanded -> Failed (no ack after all retries).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestPunchState {
    Commanded,
    Acked,
    Received,
    Failed,
}

impl TestPunchState {
    pub fn as_str(self) -> &'static str {
        match self {
            TestPunchState::Commanded => "commanded",
            TestPunchState::Acked => "acked",
            TestPunchState::Received => "received",
            TestPunchState::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone)]
pub struct NodeTestPunch {
    pub card_id: u32,
    pub station: u8,
    pub time_s: u32,
    pub state: TestPunchState,
    /// When it was commanded.
    pub at: SystemTime,
}

#[derive(Debug, Clone, Copy)]
pub enum TestPunchEvent {
    Acked,
    Failed,
    PunchReceived { card_id: u32, station: u8, time_s: u32 },
}

pub struct DaemonState {
    pub log: VecDeque<LogEntry>,
    pub nodes: HashMap<u16, NodeStatus>,
    /// The latest test punch commanded per node.
    pub node_test_punches: HashMap<u16, NodeTestPunch>,
    next_seq: u64,
    /// When this daemon started — the dashboard's grace period for an
    /// expected node that hasn't been heard yet counts from here.
    pub started: SystemTime,
}

impl Default for DaemonState {
    fn default() -> Self {
        Self {
            log: VecDeque::new(),
            nodes: HashMap::new(),
            node_test_punches: HashMap::new(),
            next_seq: 0,
            started: SystemTime::now(),
        }
    }
}

impl NodeStatus {
    /// The newer of the last heartbeat and the last punch — any packet from
    /// the node proves it's alive.
    pub fn last_heard(&self) -> Option<SystemTime> {
        self.last_heartbeat.max(self.last_punch)
    }
}

impl DaemonState {
    pub fn push_log(&mut self, line: String) {
        if self.log.len() >= LOG_CAPACITY {
            self.log.pop_front();
        }
        self.next_seq += 1;
        self.log.push_back(LogEntry { seq: self.next_seq, at: SystemTime::now(), line });
    }

    pub fn record_heartbeat(&mut self, node: u16, battery: Option<(u8, u16)>, si_present: Option<bool>, rssi: Option<i16>) {
        let entry = self.nodes.entry(node).or_default();
        entry.last_heartbeat = Some(SystemTime::now());
        if rssi.is_some() {
            entry.last_rssi = rssi;
        }
        if let Some((pct, mv)) = battery {
            entry.battery_pct = Some(pct);
            entry.battery_mv = Some(mv);
        }
        if let Some(present) = si_present {
            entry.si_present = Some(present);
        }
    }

    /// Starts tracking a new test punch for `node`, replacing any previous one.
    pub fn test_punch_commanded(&mut self, node: u16, card_id: u32, station: u8, time_s: u32) {
        self.node_test_punches.insert(
            node,
            NodeTestPunch { card_id, station, time_s, state: TestPunchState::Commanded, at: SystemTime::now() },
        );
    }

    pub fn test_punch_event(&mut self, node: u16, ev: TestPunchEvent) {
        let Some(tp) = self.node_test_punches.get_mut(&node) else { return };
        match ev {
            TestPunchEvent::Acked if tp.state == TestPunchState::Commanded => tp.state = TestPunchState::Acked,
            TestPunchEvent::Failed if tp.state == TestPunchState::Commanded => tp.state = TestPunchState::Failed,
            // The punch itself is the real proof — it counts even if the
            // ack got lost and the command was given up on.
            TestPunchEvent::PunchReceived { card_id, station, time_s }
                if (card_id, station, time_s) == (tp.card_id, tp.station, tp.time_s) =>
            {
                tp.state = TestPunchState::Received
            }
            _ => {}
        }
    }

    pub fn record_version(&mut self, node: u16, version: String) {
        self.nodes.entry(node).or_default().version = Some(version);
    }

    pub fn record_punch(&mut self, node: u16, rssi: Option<i16>) {
        let entry = self.nodes.entry(node).or_default();
        entry.last_punch = Some(SystemTime::now());
        if rssi.is_some() {
            entry.last_rssi = rssi;
        }
        entry.punch_count += 1;
    }
}

pub type SharedState = Arc<Mutex<DaemonState>>;

pub fn new_shared() -> SharedState {
    Arc::new(Mutex::new(DaemonState::default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_push_log_evicts_oldest_past_capacity() {
        let mut state = DaemonState::default();
        for i in 0..LOG_CAPACITY + 5 {
            state.push_log(format!("line {i}"));
        }
        assert_eq!(state.log.len(), LOG_CAPACITY);
        assert_eq!(state.log.front().unwrap().line, "line 5");
        assert_eq!(state.log.back().unwrap().line, format!("line {}", LOG_CAPACITY + 4));
    }

    #[test]
    fn test_seq_keeps_increasing_past_eviction() {
        let mut state = DaemonState::default();
        for _ in 0..LOG_CAPACITY + 5 {
            state.push_log("line".to_string());
        }
        // Oldest surviving entry is the 6th pushed (1-indexed seq == 6), not
        // reset to 1 just because earlier entries were evicted.
        assert_eq!(state.log.front().unwrap().seq, 6);
        assert_eq!(state.log.back().unwrap().seq, (LOG_CAPACITY + 5) as u64);
    }

    #[test]
    fn test_punch_progress_commanded_acked_received() {
        let mut state = DaemonState::default();
        state.test_punch_commanded(10, 511764, 31, 43200);
        assert_eq!(state.node_test_punches[&10].state, TestPunchState::Commanded);
        state.test_punch_event(10, TestPunchEvent::Acked);
        assert_eq!(state.node_test_punches[&10].state, TestPunchState::Acked);
        state.test_punch_event(10, TestPunchEvent::PunchReceived { card_id: 511764, station: 31, time_s: 43200 });
        assert_eq!(state.node_test_punches[&10].state, TestPunchState::Received);
        // A late ack (retry) doesn't move it backwards.
        state.test_punch_event(10, TestPunchEvent::Acked);
        assert_eq!(state.node_test_punches[&10].state, TestPunchState::Received);
    }

    #[test]
    fn test_punch_received_ignores_non_matching_punch() {
        let mut state = DaemonState::default();
        state.test_punch_commanded(10, 511764, 31, 43200);
        state.test_punch_event(10, TestPunchEvent::PunchReceived { card_id: 511764, station: 31, time_s: 43201 });
        state.test_punch_event(10, TestPunchEvent::PunchReceived { card_id: 1, station: 31, time_s: 43200 });
        state.test_punch_event(11, TestPunchEvent::PunchReceived { card_id: 511764, station: 31, time_s: 43200 });
        assert_eq!(state.node_test_punches[&10].state, TestPunchState::Commanded);
        assert!(!state.node_test_punches.contains_key(&11));
        state.test_punch_event(10, TestPunchEvent::Failed);
        assert_eq!(state.node_test_punches[&10].state, TestPunchState::Failed);
    }

    #[test]
    fn test_record_heartbeat_updates_rssi() {
        let mut state = DaemonState::default();
        state.record_heartbeat(5, None, None, Some(-72));
        assert_eq!(state.nodes[&5].last_rssi, Some(-72));
        state.record_heartbeat(5, None, None, None);
        assert_eq!(state.nodes[&5].last_rssi, Some(-72));
    }

    #[test]
    fn test_last_heard_is_newest_of_heartbeat_and_punch() {
        let t1 = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(100);
        let t2 = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(200);
        let mut n = NodeStatus::default();
        assert_eq!(n.last_heard(), None);
        n.last_heartbeat = Some(t1);
        assert_eq!(n.last_heard(), Some(t1));
        n.last_punch = Some(t2);
        assert_eq!(n.last_heard(), Some(t2));
        n.last_heartbeat = Some(t2 + std::time::Duration::from_secs(1));
        assert_eq!(n.last_heard(), n.last_heartbeat);
    }

    #[test]
    fn test_record_heartbeat_preserves_battery_when_not_resent() {
        let mut state = DaemonState::default();
        state.record_heartbeat(5, Some((80, 3900)), None, None);
        state.record_heartbeat(5, None, None, None); // bare "HB", no battery data this time
        let node = &state.nodes[&5];
        assert_eq!(node.battery_pct, Some(80));
        assert_eq!(node.battery_mv, Some(3900));
    }

    #[test]
    fn test_record_heartbeat_preserves_si_present_when_not_resent() {
        let mut state = DaemonState::default();
        state.record_heartbeat(5, None, Some(true), None);
        state.record_heartbeat(5, None, None, None); // a later heartbeat that didn't report SI status
        assert_eq!(state.nodes[&5].si_present, Some(true));
    }

    #[test]
    fn test_record_heartbeat_updates_si_present_when_it_changes() {
        let mut state = DaemonState::default();
        state.record_heartbeat(5, None, Some(true), None);
        state.record_heartbeat(5, None, Some(false), None);
        assert_eq!(state.nodes[&5].si_present, Some(false));
    }

    #[test]
    fn test_record_version_tracks_separately_from_heartbeat() {
        let mut state = DaemonState::default();
        state.record_heartbeat(5, Some((80, 3900)), None, None);
        state.record_version(5, "0.1.0+a1b2c3d4".to_string());
        let node = &state.nodes[&5];
        assert_eq!(node.version.as_deref(), Some("0.1.0+a1b2c3d4"));
        assert_eq!(node.battery_pct, Some(80));
    }

    #[test]
    fn test_record_version_overwrites_previous_value() {
        let mut state = DaemonState::default();
        state.record_version(5, "0.1.0+a1b2c3d4".to_string());
        state.record_version(5, "0.1.0+deadbeef.dirty".to_string());
        assert_eq!(state.nodes[&5].version.as_deref(), Some("0.1.0+deadbeef.dirty"));
    }

    #[test]
    fn test_record_punch_tracks_separately_from_heartbeat() {
        let mut state = DaemonState::default();
        state.record_punch(7, Some(-80));
        let node = &state.nodes[&7];
        assert!(node.last_punch.is_some());
        assert!(node.last_heartbeat.is_none());
        assert_eq!(node.last_rssi, Some(-80));
        assert_eq!(node.punch_count, 1);
    }

    #[test]
    fn test_record_punch_increments_count_per_node() {
        let mut state = DaemonState::default();
        state.record_punch(7, Some(-80));
        state.record_punch(7, Some(-75));
        state.record_punch(9, Some(-60));

        assert_eq!(state.nodes[&7].punch_count, 2);
        assert_eq!(state.nodes[&9].punch_count, 1);
        // Most recent rssi wins, count doesn't reset it.
        assert_eq!(state.nodes[&7].last_rssi, Some(-75));
    }
}
