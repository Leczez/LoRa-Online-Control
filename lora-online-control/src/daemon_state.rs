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

use crate::protocol::OtaProgress;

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
    /// Chip temperature (°C) from the node's last heartbeat that had one.
    pub chip_temp_c: Option<i8>,
    /// Battery temperature (°C) from the node's last heartbeat that had one.
    pub battery_temp_c: Option<i8>,
    /// The node's last `CFG` reply: when, and its key=value pairs.
    pub config: Option<(SystemTime, Vec<(String, String)>)>,
    /// The node's last `STAT` reply: when, punches still held, uptime (s).
    pub status: Option<(SystemTime, u32, u64)>,
    /// The latest ping per distinct path ending at this node.
    pub pings: Vec<PingResult>,
    /// The last reboot requested for this node and how far it got.
    pub reboot: Option<(SystemTime, RebootState)>,
    /// The last firmware update requested for this node and how far it got.
    pub update: Option<UpdateStatus>,
    /// How far the node's SI master clock is off (s), from its last heartbeat;
    /// None = unknown (no master, node not synced, or older firmware).
    pub si_clock_offset_s: Option<i16>,
    /// The last "set SI clock" command for this node and its result.
    pub si_clock_set: Option<SiClockSet>,
}

/// How far a "set SI clock" command (`siclock=1`) has got on a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SiClockState {
    Requested,
    Acked,
    Ok,
    NotSynced,
    NoMaster,
    Failed,
    NoAnswer,
}

impl SiClockState {
    pub fn as_str(self) -> &'static str {
        match self {
            SiClockState::Requested => "requested",
            SiClockState::Acked => "acked",
            SiClockState::Ok => "ok",
            SiClockState::NotSynced => "notsynced",
            SiClockState::NoMaster => "nomaster",
            SiClockState::Failed => "failed",
            SiClockState::NoAnswer => "no_answer",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SiClockSet {
    pub state: SiClockState,
    /// The master's offset after setting (only with Ok).
    pub offset_s: Option<i32>,
    pub at: SystemTime,
}

/// How far a firmware update (`Setting::Update`) has got on a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateState {
    Requested,
    Acked,
    Checking,
    Downloading,
    /// The node came back with the version it was downloading.
    Updated,
    UpToDate,
    /// The node came back with another version than it downloaded.
    RolledBack,
    Failed,
    /// No ack after all retries.
    NoAnswer,
}

impl UpdateState {
    pub fn as_str(self) -> &'static str {
        match self {
            UpdateState::Requested => "requested",
            UpdateState::Acked => "acked",
            UpdateState::Checking => "checking",
            UpdateState::Downloading => "downloading",
            UpdateState::Updated => "updated",
            UpdateState::UpToDate => "uptodate",
            UpdateState::RolledBack => "rolled_back",
            UpdateState::Failed => "failed",
            UpdateState::NoAnswer => "no_answer",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpdateStatus {
    pub state: UpdateState,
    /// Failure reason, or the server's version for `UpToDate`.
    pub detail: Option<String>,
    /// The version the node said it was downloading.
    pub target_version: Option<String>,
    /// When `state` was last set.
    pub at: SystemTime,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PingResult {
    /// Full route, this station first, the target last.
    pub path: Vec<u16>,
    pub seq: u16,
    pub sent: SystemTime,
    pub outcome: PingOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PingOutcome {
    Pending,
    /// One RSSI per hop received, out and back.
    Answered { rssis: Vec<Option<i16>>, rtt_ms: u64 },
    NoAnswer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebootState {
    Requested,
    Acked,
    /// The node announced itself after restarting.
    Rebooted,
    /// No ack and no boot announcement after all retries.
    NoAnswer,
}

impl RebootState {
    pub fn as_str(self) -> &'static str {
        match self {
            RebootState::Requested => "requested",
            RebootState::Acked => "acked",
            RebootState::Rebooted => "rebooted",
            RebootState::NoAnswer => "no_answer",
        }
    }
}

/// At SF11 a short frame is ~0.7 s on air; allow 4 s per hop each way.
pub const PING_TIMEOUT_PER_HOP: std::time::Duration = std::time::Duration::from_secs(4);

/// How many distinct ping paths to remember per node.
const MAX_PINGS_PER_NODE: usize = 8;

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

    /// Temperatures from a heartbeat; a missing one keeps the last value.
    pub fn record_temps(&mut self, node: u16, chip_temp_c: Option<i8>, battery_temp_c: Option<i8>) {
        let entry = self.nodes.entry(node).or_default();
        if chip_temp_c.is_some() {
            entry.chip_temp_c = chip_temp_c;
        }
        if battery_temp_c.is_some() {
            entry.battery_temp_c = battery_temp_c;
        }
    }

    pub fn record_config(&mut self, node: u16, fields: Vec<(String, String)>) {
        self.nodes.entry(node).or_default().config = Some((SystemTime::now(), fields));
    }

    /// A `STAT` reply also counts as a heartbeat: battery, SI master, alive.
    pub fn record_status(&mut self, node: u16, battery: Option<(u8, u16)>, si_present: Option<bool>, queue: u32, uptime_s: u64) {
        self.record_heartbeat(node, battery, si_present, None);
        self.nodes.entry(node).or_default().status = Some((SystemTime::now(), queue, uptime_s));
    }

    /// A ping along `path` (this station first) has been sent.
    pub fn ping_sent(&mut self, path: Vec<u16>, seq: u16) {
        let Some(&target) = path.last() else { return };
        let pings = &mut self.nodes.entry(target).or_default().pings;
        pings.retain(|p| p.path != path);
        pings.insert(0, PingResult { path, seq, sent: SystemTime::now(), outcome: PingOutcome::Pending });
        pings.truncate(MAX_PINGS_PER_NODE);
    }

    /// The `PONG` for `seq` came back; ignored if that ping already timed out.
    pub fn ping_done(&mut self, seq: u16, rssis: Vec<Option<i16>>) {
        for node in self.nodes.values_mut() {
            if let Some(p) = node.pings.iter_mut().find(|p| p.seq == seq && p.outcome == PingOutcome::Pending) {
                let rtt_ms = SystemTime::now().duration_since(p.sent).unwrap_or_default().as_millis() as u64;
                p.outcome = PingOutcome::Answered { rssis, rtt_ms };
                return;
            }
        }
    }

    /// Pending pings older than 4 s × 2 × hops become NoAnswer.
    pub fn expire_pings(&mut self, now: SystemTime) {
        for node in self.nodes.values_mut() {
            for p in node.pings.iter_mut().filter(|p| p.outcome == PingOutcome::Pending) {
                let hops = p.path.len().saturating_sub(1) as u32;
                if now.duration_since(p.sent).unwrap_or_default() > PING_TIMEOUT_PER_HOP * 2 * hops {
                    p.outcome = PingOutcome::NoAnswer;
                }
            }
        }
    }

    pub fn set_reboot(&mut self, node: u16, state: RebootState) {
        self.nodes.entry(node).or_default().reboot = Some((SystemTime::now(), state));
    }

    /// Sets a node's update state, keeping the target version and clearing
    /// the detail.
    pub fn set_update(&mut self, node: u16, state: UpdateState) {
        self.put_update(node, state, None, None);
    }

    fn put_update(&mut self, node: u16, state: UpdateState, detail: Option<String>, target: Option<String>) {
        let entry = self.nodes.entry(node).or_default();
        let target_version = target.or_else(|| entry.update.as_ref().and_then(|u| u.target_version.clone()));
        entry.update = Some(UpdateStatus { state, detail, target_version, at: SystemTime::now() });
    }

    /// The node acked `update=`: only moves a request forward, so a late ack
    /// (from a retry) can't overwrite progress the node already reported.
    pub fn update_acked(&mut self, node: u16) {
        if self.update_state_is(node, &[UpdateState::Requested, UpdateState::NoAnswer]) {
            self.set_update(node, UpdateState::Acked);
        }
    }

    /// All retries of `update=` went unacked: only a still-unanswered request
    /// becomes `NoAnswer` (OTA frames may have arrived meanwhile).
    pub fn update_no_answer(&mut self, node: u16) {
        if self.update_state_is(node, &[UpdateState::Requested]) {
            self.set_update(node, UpdateState::NoAnswer);
        }
    }

    fn update_state_is(&self, node: u16, states: &[UpdateState]) -> bool {
        self.nodes.get(&node).and_then(|n| n.update.as_ref()).is_some_and(|u| states.contains(&u.state))
    }

    /// Whether some node is updating right now (requested within the last
    /// few minutes and not finished) — the firmware is only served then.
    pub fn update_in_progress(&self) -> bool {
        const ACTIVE: [UpdateState; 4] =
            [UpdateState::Requested, UpdateState::Acked, UpdateState::Checking, UpdateState::Downloading];
        let fresh = |at: SystemTime| at.elapsed().is_ok_and(|d| d < std::time::Duration::from_secs(300));
        self.nodes.values().filter_map(|n| n.update.as_ref()).any(|u| ACTIVE.contains(&u.state) && fresh(u.at))
    }

    pub fn set_si_clock(&mut self, node: u16, state: SiClockState) {
        self.nodes.entry(node).or_default().si_clock_set = Some(SiClockSet { state, offset_s: None, at: SystemTime::now() });
    }

    fn si_clock_state_is(&self, node: u16, states: &[SiClockState]) -> bool {
        self.nodes.get(&node).and_then(|n| n.si_clock_set.as_ref()).is_some_and(|c| states.contains(&c.state))
    }

    /// Only moves a request forward (a late ack can't hide a result).
    pub fn si_clock_acked(&mut self, node: u16) {
        if self.si_clock_state_is(node, &[SiClockState::Requested, SiClockState::NoAnswer]) {
            self.set_si_clock(node, SiClockState::Acked);
        }
    }

    /// Acked, but the node's SICLOCK result never arrived.
    pub fn si_clock_report_missing(&mut self, node: u16) {
        if self.si_clock_state_is(node, &[SiClockState::Acked]) {
            self.set_si_clock(node, SiClockState::NoAnswer);
        }
    }

    pub fn si_clock_no_answer(&mut self, node: u16) {
        if self.si_clock_state_is(node, &[SiClockState::Requested]) {
            self.set_si_clock(node, SiClockState::NoAnswer);
        }
    }

    /// Records a node's `SICLOCK` report.
    pub fn record_si_clock_report(&mut self, node: u16, result: &crate::protocol::SiClockResult) {
        use crate::protocol::SiClockResult;
        let (state, offset_s) = match result {
            SiClockResult::Ok(o) => (SiClockState::Ok, Some(*o)),
            SiClockResult::NotSynced => (SiClockState::NotSynced, None),
            SiClockResult::NoMaster => (SiClockState::NoMaster, None),
            SiClockResult::Failed => (SiClockState::Failed, None),
        };
        let n = self.nodes.entry(node).or_default();
        n.si_clock_set = Some(SiClockSet { state, offset_s, at: SystemTime::now() });
        // The master was just read back: the warning goes now, not at the
        // next heartbeat.
        if let Some(o) = offset_s {
            n.si_clock_offset_s = Some(o.clamp(-(i16::MAX as i32), i16::MAX as i32) as i16);
        }
    }

    /// The SI master offset from a node's heartbeat (None = not reported).
    pub fn record_si_clock_offset(&mut self, node: u16, offset_s: Option<i16>) {
        self.nodes.entry(node).or_default().si_clock_offset_s = offset_s;
    }

    /// Records an `OTA` progress frame from a node.
    pub fn record_ota(&mut self, node: u16, progress: &OtaProgress) {
        match progress {
            OtaProgress::Checking => self.put_update(node, UpdateState::Checking, None, None),
            OtaProgress::UpToDate(v) => self.put_update(node, UpdateState::UpToDate, Some(v.clone()), None),
            OtaProgress::Downloading(v) => self.put_update(node, UpdateState::Downloading, None, Some(v.clone())),
            OtaProgress::Failed(r) => self.put_update(node, UpdateState::Failed, Some(r.clone()), None),
        }
    }

    /// A node announced `version` (it booted, or answered a query): settles
    /// an update in progress. After `Downloading`: the downloaded version
    /// means updated, anything else rolled back. Before it (`Acked` or
    /// `Checking`): the node restarted mid-update, which failed.
    pub fn update_version_seen(&mut self, node: u16, version: &str) {
        let Some(u) = self.nodes.get(&node).and_then(|n| n.update.as_ref()) else { return };
        match u.state {
            UpdateState::Downloading => {
                let state = if u.target_version.as_deref() == Some(version) { UpdateState::Updated } else { UpdateState::RolledBack };
                self.put_update(node, state, None, None);
            }
            UpdateState::Acked | UpdateState::Checking => {
                self.put_update(node, UpdateState::Failed, Some("restarted".to_string()), None)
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

    fn update_state(s: &DaemonState, node: u16) -> Option<(UpdateState, Option<String>, Option<String>)> {
        s.nodes.get(&node)?.update.as_ref().map(|u| (u.state, u.detail.clone(), u.target_version.clone()))
    }

    #[test]
    fn si_clock_states() {
        use crate::protocol::SiClockResult;
        let state_of = |s: &DaemonState, n: u16| s.nodes.get(&n).and_then(|n| n.si_clock_set.as_ref()).map(|c| (c.state, c.offset_s));
        let mut s = DaemonState::default();
        s.set_si_clock(10, SiClockState::Requested);
        s.si_clock_acked(10);
        assert_eq!(state_of(&s, 10), Some((SiClockState::Acked, None)));
        s.record_si_clock_offset(10, Some(11520));
        s.record_si_clock_report(10, &SiClockResult::Ok(-1));
        assert_eq!(state_of(&s, 10), Some((SiClockState::Ok, Some(-1))));
        assert_eq!(s.nodes[&10].si_clock_offset_s, Some(-1), "a set clock clears the warning at once");
        s.si_clock_report_missing(10);
        assert_eq!(state_of(&s, 10).unwrap().0, SiClockState::Ok, "only an acked request can go missing");
        s.si_clock_acked(10);
        s.si_clock_no_answer(10);
        assert_eq!(state_of(&s, 10).unwrap().0, SiClockState::Ok, "late ack / give-up don't regress");
        s.set_si_clock(11, SiClockState::Requested);
        s.si_clock_no_answer(11);
        assert_eq!(state_of(&s, 11).unwrap().0, SiClockState::NoAnswer);
        s.set_si_clock(13, SiClockState::Requested);
        s.si_clock_acked(13);
        s.si_clock_report_missing(13);
        assert_eq!(state_of(&s, 13).unwrap().0, SiClockState::NoAnswer, "acked but no SICLOCK");
        s.record_si_clock_report(12, &SiClockResult::NotSynced);
        assert_eq!(SiClockState::NotSynced.as_str(), "notsynced");
        assert_eq!(state_of(&s, 12).unwrap().0, SiClockState::NotSynced);
        s.record_si_clock_offset(10, Some(11520));
        assert_eq!(s.nodes[&10].si_clock_offset_s, Some(11520));
        s.record_si_clock_offset(10, None);
        assert_eq!(s.nodes[&10].si_clock_offset_s, None, "a heartbeat without the field = unknown");
    }

    #[test]
    fn late_ack_and_no_answer_dont_regress_progress() {
        let mut s = DaemonState::default();
        s.record_ota(10, &OtaProgress::Downloading("0.4.1+x".into()));
        s.update_acked(10);
        assert_eq!(update_state(&s, 10).unwrap().0, UpdateState::Downloading);
        s.set_update(11, UpdateState::Requested);
        s.update_acked(11);
        assert_eq!(update_state(&s, 11).unwrap().0, UpdateState::Acked);
        s.record_ota(12, &OtaProgress::Checking);
        s.update_no_answer(12);
        assert_eq!(update_state(&s, 12).unwrap().0, UpdateState::Checking);
        s.set_update(13, UpdateState::Requested);
        s.update_no_answer(13);
        assert_eq!(update_state(&s, 13).unwrap().0, UpdateState::NoAnswer);
        s.update_acked(13);
        assert_eq!(update_state(&s, 13).unwrap().0, UpdateState::Acked);
    }

    #[test]
    fn record_ota_moves_states() {
        let mut s = DaemonState::default();
        s.record_ota(10, &OtaProgress::Checking);
        assert_eq!(update_state(&s, 10).unwrap().0, UpdateState::Checking);
        s.record_ota(10, &OtaProgress::Downloading("0.4.1+x".into()));
        assert_eq!(update_state(&s, 10), Some((UpdateState::Downloading, None, Some("0.4.1+x".into()))));
        s.record_ota(11, &OtaProgress::UpToDate("0.4.0+y".into()));
        assert_eq!(update_state(&s, 11).map(|u| (u.0, u.1)), Some((UpdateState::UpToDate, Some("0.4.0+y".into()))));
        s.record_ota(12, &OtaProgress::Failed("wifi".into()));
        assert_eq!(update_state(&s, 12).map(|u| (u.0, u.1)), Some((UpdateState::Failed, Some("wifi".into()))));
        assert_eq!(UpdateState::RolledBack.as_str(), "rolled_back");
        assert_eq!(UpdateState::UpToDate.as_str(), "uptodate");
        assert_eq!(UpdateState::NoAnswer.as_str(), "no_answer");
    }

    #[test]
    fn version_after_download_marks_updated_or_rolled_back() {
        let mut s = DaemonState::default();
        s.record_ota(10, &OtaProgress::Downloading("0.4.1+x".into()));
        s.update_version_seen(10, "0.4.1+x");
        assert_eq!(update_state(&s, 10).unwrap().0, UpdateState::Updated);
        s.record_ota(11, &OtaProgress::Downloading("0.4.1+x".into()));
        s.update_version_seen(11, "0.4.0+old");
        assert_eq!(update_state(&s, 11).unwrap().0, UpdateState::RolledBack);
    }

    #[test]
    fn version_while_acked_or_checking_marks_failed_restarted() {
        let mut s = DaemonState::default();
        s.set_update(10, UpdateState::Acked);
        s.update_version_seen(10, "0.4.0+a");
        assert_eq!(update_state(&s, 10).map(|u| (u.0, u.1)), Some((UpdateState::Failed, Some("restarted".into()))));
        s.record_ota(11, &OtaProgress::Checking);
        s.update_version_seen(11, "0.4.0+a");
        assert_eq!(update_state(&s, 11).map(|u| (u.0, u.1)), Some((UpdateState::Failed, Some("restarted".into()))));
    }

    #[test]
    fn version_in_other_states_changes_nothing() {
        let mut s = DaemonState::default();
        s.update_version_seen(9, "0.4.0+a");
        assert_eq!(update_state(&s, 9), None);
        for (node, p) in [(10, OtaProgress::UpToDate("0.4.0+a".into())), (11, OtaProgress::Failed("wifi".into()))] {
            s.record_ota(node, &p);
            let before = update_state(&s, node);
            s.update_version_seen(node, "0.5.0+z");
            assert_eq!(update_state(&s, node), before);
        }
        s.record_ota(12, &OtaProgress::Downloading("0.4.1+x".into()));
        s.update_version_seen(12, "0.4.1+x");
        s.update_version_seen(12, "0.4.0+old");
        assert_eq!(update_state(&s, 12).unwrap().0, UpdateState::Updated);
    }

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
    fn record_temps_keeps_last_known_values() {
        let mut state = DaemonState::default();
        state.record_temps(10, Some(41), None);
        state.record_temps(10, None, Some(25));
        let n = &state.nodes[&10];
        assert_eq!((n.chip_temp_c, n.battery_temp_c), (Some(41), Some(25)));
    }

    #[test]
    fn record_config_and_status_update_node() {
        let mut state = DaemonState::default();
        state.record_config(10, vec![("sf".into(), "11".into())]);
        state.record_status(10, Some((83, 3990)), Some(true), 2, 600);
        let n = &state.nodes[&10];
        assert_eq!(n.config.as_ref().unwrap().1, vec![("sf".to_string(), "11".to_string())]);
        let st = n.status.as_ref().unwrap();
        assert_eq!((st.1, st.2), (2, 600));
        assert_eq!((n.battery_pct, n.battery_mv, n.si_present), (Some(83), Some(3990), Some(true)));
        assert!(n.last_heard().is_some(), "a status reply proves the node is alive");
    }

    #[test]
    fn ping_sent_then_done_records_rtt_and_rssis() {
        let mut state = DaemonState::default();
        state.ping_sent(vec![1, 10, 12], 7);
        assert_eq!(state.nodes[&12].pings[0].outcome, PingOutcome::Pending);
        state.ping_done(7, vec![Some(-72), Some(-104), Some(-101), Some(-70)]);
        match &state.nodes[&12].pings[0].outcome {
            PingOutcome::Answered { rssis, .. } => assert_eq!(rssis.len(), 4),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn ping_times_out_to_no_answer() {
        let mut state = DaemonState::default();
        state.ping_sent(vec![1, 10], 1);
        state.ping_sent(vec![1, 10, 12], 2);
        let sent = state.nodes[&12].pings[0].sent;
        // 1 hop: 8 s; 2 hops: 16 s.
        state.expire_pings(sent + std::time::Duration::from_secs(9));
        assert_eq!(state.nodes[&10].pings[0].outcome, PingOutcome::NoAnswer);
        assert_eq!(state.nodes[&12].pings[0].outcome, PingOutcome::Pending);
        state.expire_pings(sent + std::time::Duration::from_secs(17));
        assert_eq!(state.nodes[&12].pings[0].outcome, PingOutcome::NoAnswer);
        // A late answer doesn't resurrect it.
        state.ping_done(2, vec![None]);
        assert_eq!(state.nodes[&12].pings[0].outcome, PingOutcome::NoAnswer);
    }

    #[test]
    fn pings_keep_latest_per_path() {
        let mut state = DaemonState::default();
        state.ping_sent(vec![1, 12], 1);
        state.ping_sent(vec![1, 10, 12], 2);
        state.ping_sent(vec![1, 12], 3);
        let pings = &state.nodes[&12].pings;
        assert_eq!(pings.len(), 2);
        assert!(pings.iter().any(|p| p.path == vec![1, 12] && p.seq == 3));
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
