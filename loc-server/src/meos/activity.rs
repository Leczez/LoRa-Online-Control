// roc-server/src/activity.rs
//
// In-process activity tracking for the web dashboard: a bounded request
// log, and a "last seen per source" table built from the `source` field
// every pushed punch already carries (lora-server's own node address, or
// "local"/"test" — see lora-server/src/punch_buffer.rs). Self-contained
// deliberately: this doesn't fetch lora-server's own dashboard/state over
// HTTP, so it keeps working even if that's unreachable — it only reflects
// what roc-server has actually observed itself.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

const LOG_CAPACITY: usize = 200;

#[derive(Debug, Clone)]
pub struct LogEntry {
    pub at: SystemTime,
    pub line: String,
}

#[derive(Debug, Clone, Default)]
pub struct SourceStatus {
    pub last_seen: Option<SystemTime>,
    pub punch_count: u64,
}

/// What roc-server has seen of MeOS's polling, for the dashboard's "is
/// MeOS getting punches?" checks.
#[derive(Debug, Clone, Default)]
pub struct MeosState {
    pub last_poll: Option<SystemTime>,
    /// "roc" or "mip" — whichever protocol the last accepted poll used.
    pub protocol: Option<&'static str>,
    /// The lastId/lastid the most recent accepted poll sent.
    pub last_poll_last_id: Option<i64>,
    /// The highest lastId MeOS has sent since start: every punch with an id
    /// at or below it has been fetched.
    pub max_last_id: Option<i64>,
    /// When a poll was last rejected, and the competition ID it carried.
    pub last_rejected: Option<(SystemTime, String)>,
}

#[derive(Default)]
pub struct ActivityState {
    pub log: VecDeque<LogEntry>,
    pub sources: HashMap<String, SourceStatus>,
    pub meos: MeosState,
}

/// Unfetched punches (count, oldest received unix seconds) as reported to
/// the dashboard — `None` until MeOS has polled since this server started,
/// since before that there's no way to know what it already has.
pub fn unfetched_summary(max_last_id: Option<i64>, store_result: Option<(usize, Option<i64>)>) -> Option<(usize, Option<i64>)> {
    max_last_id.and(store_result)
}

impl ActivityState {
    pub fn push_log(&mut self, line: String) {
        if self.log.len() >= LOG_CAPACITY {
            self.log.pop_front();
        }
        self.log.push_back(LogEntry { at: SystemTime::now(), line });
    }

    pub fn record_poll(&mut self, protocol: &'static str, last_id: i64) {
        let m = &mut self.meos;
        m.last_poll = Some(SystemTime::now());
        m.protocol = Some(protocol);
        m.last_poll_last_id = Some(last_id);
        m.max_last_id = Some(m.max_last_id.map_or(last_id, |prev| prev.max(last_id)));
    }

    pub fn record_rejected(&mut self, competition_id: String) {
        self.meos.last_rejected = Some((SystemTime::now(), competition_id));
    }

    pub fn record_source(&mut self, source: &str) {
        let entry = self.sources.entry(source.to_string()).or_default();
        entry.last_seen = Some(SystemTime::now());
        entry.punch_count += 1;
    }
}

pub type SharedActivity = Arc<Mutex<ActivityState>>;

pub fn new_shared() -> SharedActivity {
    Arc::new(Mutex::new(ActivityState::default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_poll_keeps_max_last_id() {
        let mut state = ActivityState::default();
        assert!(state.meos.last_poll.is_none());
        state.record_poll("roc", 7);
        state.record_poll("roc", 5); // a fresh MeOS setup restarting at a lower id
        assert_eq!(state.meos.max_last_id, Some(7));
        assert_eq!(state.meos.last_poll_last_id, Some(5));
        assert_eq!(state.meos.protocol, Some("roc"));
        assert!(state.meos.last_poll.is_some());
        state.record_rejected("abc".to_string());
        assert_eq!(state.meos.last_rejected.as_ref().map(|r| r.1.as_str()), Some("abc"));
    }

    #[test]
    fn unfetched_is_none_before_first_poll() {
        assert_eq!(unfetched_summary(None, Some((3, Some(100)))), None);
        assert_eq!(unfetched_summary(Some(4), Some((3, Some(100)))), Some((3, Some(100))));
        assert_eq!(unfetched_summary(Some(4), None), None);
    }

    #[test]
    fn test_record_source_tracks_count_and_last_seen() {
        let mut state = ActivityState::default();
        state.record_source("local");
        state.record_source("local");
        state.record_source("10");

        assert_eq!(state.sources["local"].punch_count, 2);
        assert_eq!(state.sources["10"].punch_count, 1);
        assert!(state.sources["local"].last_seen.is_some());
    }

    #[test]
    fn test_push_log_evicts_oldest_past_capacity() {
        let mut state = ActivityState::default();
        for i in 0..LOG_CAPACITY + 3 {
            state.push_log(format!("entry {i}"));
        }
        assert_eq!(state.log.len(), LOG_CAPACITY);
        assert_eq!(state.log.front().unwrap().line, "entry 3");
    }
}
