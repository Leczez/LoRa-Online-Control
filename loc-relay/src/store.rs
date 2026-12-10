//! The relay's storage: punches in SQLite (durable); gateway health, frames
//! and the command outbox in memory.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::Mutex;

use loc_gateway_core::relay::{OutboxEntry, RelayedItem, RelayedPunch};
use loc_gateway_core::sync::{QueuedPunch, RelayedFrame, SyncRequest};
use rusqlite::{params, Connection};

/// Frames older than this are dropped.
const FRAME_TTL_MS: i64 = 10 * 60 * 1000;
/// IDs with nothing stored and no sync for this long are forgotten, and
/// punches nobody has fetched for this long are dropped (the relay is a
/// buffer, not an archive; it also frees IDs filled by junk).
const IDLE_FORGET_MS: i64 = 30 * 24 * 3600 * 1000;
const PUNCH_RETENTION_MS: i64 = 30 * 24 * 3600 * 1000;
/// What one gateway's outbox may hold.
const MAX_OUTBOX_COMMANDS: usize = 100;
const MAX_GATEWAY_CMDS: usize = 16;

/// What a relay accepts before it refuses (so a public relay can't be filled).
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub per_id_punches: usize,
    pub total_punches: usize,
    pub ids: usize,
    pub frames_per_id: usize,
    pub gateways_per_id: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self { per_id_punches: 20_000, total_punches: 200_000, ids: 1000, frames_per_id: 1000, gateways_per_id: 64 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Saved {
    New,
    Already,
    /// Over a cap: not saved, so not to be confirmed.
    Full,
}

/// Why a gateway's sync was refused a place: a new competition ID beyond the
/// relay's limit, or one ID with too many gateways.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    Ids,
    Gateways,
}

/// The latest sync of one gateway.
#[derive(Debug, Clone, PartialEq)]
pub struct GatewayRow {
    pub version: String,
    pub battery_pct: Option<u8>,
    pub queued: usize,
    pub last_command: u64,
    pub epoch: Option<u64>,
    pub last_sync_ms: i64,
    /// Synced since the last pull.
    pub fresh: bool,
}

/// A competition ID: 1-64 of `A-Za-z0-9._-`.
pub fn valid_competition(id: &str) -> bool {
    loc_gateway_core::relay::valid_competition_id(id)
}

struct FrameItem {
    item: u64,
    gateway: u16,
    src: u16,
    rssi: Option<i16>,
    received_ms: i64,
    age_ms: u64,
    hex: String,
    sent: bool,
}

#[derive(Default)]
struct Mem {
    ids: HashSet<String>,
    gateways: HashMap<(String, u16), GatewayRow>,
    frames: HashMap<String, VecDeque<FrameItem>>,
    outbox: HashMap<(String, u16), OutboxEntry>,
    next_frame_item: u64,
    /// Punch items handed to the local server at least once (memory only: it
    /// only feeds the clear page's "not yet fetched" count).
    fetched: HashSet<u64>,
}

pub struct Store {
    db: Mutex<Connection>,
    mem: Mutex<Mem>,
    limits: Limits,
}

impl Store {
    pub fn open(path: &Path) -> anyhow::Result<Store> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        Self::from_connection(Connection::open(path)?, Limits::default())
    }

    pub fn open_memory() -> Store {
        Self::with_limits(Limits::default())
    }

    pub fn with_limits(limits: Limits) -> Store {
        Self::from_connection(Connection::open_in_memory().expect("in-memory database"), limits).expect("schema")
    }

    fn from_connection(conn: Connection, limits: Limits) -> anyhow::Result<Store> {
        // WAL: readers don't block the writer; FULL: a commit is on disk
        // before it is confirmed to a gateway.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS punches (
                item INTEGER PRIMARY KEY AUTOINCREMENT,
                cid TEXT NOT NULL,
                gateway INTEGER NOT NULL,
                seq INTEGER NOT NULL,
                src INTEGER NOT NULL,
                rssi INTEGER,
                received_ms INTEGER NOT NULL,
                age_ms INTEGER NOT NULL,
                hex TEXT NOT NULL,
                UNIQUE (cid, gateway, seq, hex)
            );
            CREATE INDEX IF NOT EXISTS punches_by_cid ON punches (cid, item);",
        )?;
        let ids: HashSet<String> = {
            let mut stmt = conn.prepare("SELECT DISTINCT cid FROM punches")?;
            let rows = stmt.query_map([], |r| r.get(0))?;
            rows.collect::<Result<_, _>>()?
        };
        Ok(Store { db: Mutex::new(conn), mem: Mutex::new(Mem { ids, next_frame_item: 1, ..Default::default() }), limits })
    }

    /// Saves a batch in one transaction; one result per punch.
    pub fn save_punches(&self, cid: &str, gateway: u16, ps: &[QueuedPunch], now_ms: i64) -> Vec<Saved> {
        if ps.is_empty() {
            return Vec::new();
        }
        let mut db = self.db.lock().unwrap();
        let Ok(tx) = db.transaction() else { return vec![Saved::Full; ps.len()] };
        // On a failed count assume full: refusing is safe, confirming isn't.
        let mut per_id = tx.query_row("SELECT COUNT(*) FROM punches WHERE cid = ?1", [cid], |r| r.get::<_, i64>(0)).unwrap_or(i64::MAX) as usize;
        let mut total = tx.query_row("SELECT COUNT(*) FROM punches", [], |r| r.get::<_, i64>(0)).unwrap_or(i64::MAX) as usize;
        let mut out = Vec::with_capacity(ps.len());
        for p in ps {
            let exists: bool = tx
                .query_row(
                    "SELECT 1 FROM punches WHERE cid = ?1 AND gateway = ?2 AND seq = ?3 AND hex = ?4",
                    params![cid, gateway, p.seq as i64, p.hex],
                    |_| Ok(true),
                )
                .unwrap_or(false);
            if exists {
                out.push(Saved::Already);
                continue;
            }
            if per_id >= self.limits.per_id_punches || total >= self.limits.total_punches {
                out.push(Saved::Full);
                continue;
            }
            let inserted = tx.execute(
                "INSERT INTO punches (cid, gateway, seq, src, rssi, received_ms, age_ms, hex) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                params![cid, gateway, p.seq as i64, p.src, p.rssi, now_ms, p.age_ms as i64, p.hex],
            );
            if inserted.is_ok() {
                per_id += 1;
                total += 1;
                out.push(Saved::New);
            } else {
                out.push(Saved::Full);
            }
        }
        if tx.commit().is_err() {
            // Nothing is on disk: nothing may be confirmed.
            return vec![Saved::Full; ps.len()];
        }
        self.mem.lock().unwrap().ids.insert(cid.to_string());
        out
    }

    pub fn save_frames(&self, cid: &str, gateway: u16, frames: &[RelayedFrame], now_ms: i64) {
        let mut mem = self.mem.lock().unwrap();
        let mut next = mem.next_frame_item;
        let queue = mem.frames.entry(cid.to_string()).or_default();
        queue.retain(|f| now_ms - f.received_ms < FRAME_TTL_MS);
        for f in frames {
            queue.push_back(FrameItem { item: next, gateway, src: f.src, rssi: f.rssi, received_ms: now_ms, age_ms: f.age_ms, hex: f.hex.clone(), sent: false });
            next += 1;
        }
        while queue.len() > self.limits.frames_per_id {
            queue.pop_front();
        }
        mem.next_frame_item = next;
    }

    pub fn touch_gateway(&self, cid: &str, gateway: u16, req: &SyncRequest, now_ms: i64) -> Result<(), Refused> {
        let mut mem = self.mem.lock().unwrap();
        if !mem.ids.contains(cid) && mem.ids.len() >= self.limits.ids {
            return Err(Refused::Ids);
        }
        let known = mem.gateways.contains_key(&(cid.to_string(), gateway));
        if !known && mem.gateways.keys().filter(|(c, _)| c == cid).count() >= self.limits.gateways_per_id {
            return Err(Refused::Gateways);
        }
        mem.ids.insert(cid.to_string());
        mem.gateways.insert(
            (cid.to_string(), gateway),
            GatewayRow {
                version: req.version.clone(),
                battery_pct: req.battery_pct,
                queued: req.punches.len(),
                last_command: req.last_command,
                epoch: req.epoch,
                last_sync_ms: now_ms,
                fresh: true,
            },
        );
        Ok(())
    }

    /// The gateway's pending reply from the local server; its gateway-only
    /// commands are handed out once.
    pub fn take_outbox(&self, cid: &str, gateway: u16) -> Option<OutboxEntry> {
        let mut mem = self.mem.lock().unwrap();
        let entry = mem.outbox.get_mut(&(cid.to_string(), gateway))?;
        let out = entry.clone();
        entry.gateway_cmds.clear();
        Some(out)
    }

    /// Replaces a gateway's outbox, keeping gateway-only commands not yet
    /// delivered. Only for a gateway that has synced under this ID (a pull
    /// can't create state), and capped.
    pub fn put_outbox(&self, cid: &str, entry: &OutboxEntry) {
        let mut mem = self.mem.lock().unwrap();
        let key = (cid.to_string(), entry.gateway);
        if !mem.gateways.contains_key(&key) {
            return;
        }
        let mut merged = entry.clone();
        merged.commands.truncate(MAX_OUTBOX_COMMANDS);
        if let Some(old) = mem.outbox.get(&key) {
            let mut cmds = old.gateway_cmds.clone();
            cmds.extend(merged.gateway_cmds);
            merged.gateway_cmds = cmds;
        }
        let excess = merged.gateway_cmds.len().saturating_sub(MAX_GATEWAY_CMDS);
        merged.gateway_cmds.drain(..excess);
        mem.outbox.insert(key, merged);
    }

    /// The oldest stored punches (marks them fetched), `max` at most.
    pub fn pending(&self, cid: &str, max: usize, now_ms: i64) -> Vec<(u16, RelayedPunch)> {
        let db = self.db.lock().unwrap();
        let Ok(mut stmt) = db.prepare(
            "SELECT item, gateway, seq, src, rssi, received_ms, age_ms, hex FROM punches WHERE cid = ?1 ORDER BY item LIMIT ?2",
        ) else {
            return Vec::new();
        };
        let rows = stmt.query_map(params![cid, max as i64], |r| {
            let received: i64 = r.get(5)?;
            let age: i64 = r.get(6)?;
            Ok((
                r.get::<_, u16>(1)?,
                RelayedPunch {
                    item: r.get::<_, i64>(0)? as u64,
                    seq: r.get::<_, i64>(2)? as u64,
                    src: r.get(3)?,
                    rssi: r.get(4)?,
                    age_ms: (age + (now_ms - received).max(0)) as u64,
                    hex: r.get(7)?,
                },
            ))
        });
        let out: Vec<(u16, RelayedPunch)> = rows.map(|rows| rows.filter_map(Result::ok).collect()).unwrap_or_default();
        drop(stmt);
        drop(db);
        self.mem.lock().unwrap().fetched.extend(out.iter().map(|(_, p)| p.item));
        out
    }

    /// Frames not yet delivered (marks them delivered).
    pub fn take_frames(&self, cid: &str, now_ms: i64) -> Vec<(u16, RelayedItem)> {
        let mut mem = self.mem.lock().unwrap();
        let Some(queue) = mem.frames.get_mut(cid) else { return Vec::new() };
        queue.retain(|f| now_ms - f.received_ms < FRAME_TTL_MS);
        queue
            .iter_mut()
            .filter(|f| !f.sent)
            .map(|f| {
                f.sent = true;
                let age = f.age_ms + (now_ms - f.received_ms).max(0) as u64;
                (f.gateway, RelayedItem { item: f.item, src: f.src, rssi: f.rssi, age_ms: age, hex: f.hex.clone() })
            })
            .collect()
    }

    /// Deletes these items of this competition only.
    pub fn confirm(&self, cid: &str, punches: &[u64], frames: &[u64]) {
        if !punches.is_empty() {
            let mut db = self.db.lock().unwrap();
            let Ok(tx) = db.transaction() else { return };
            for item in punches {
                let _ = tx.execute("DELETE FROM punches WHERE cid = ?1 AND item = ?2", params![cid, *item as i64]);
            }
            let _ = tx.commit();
            let mut mem = self.mem.lock().unwrap();
            for item in punches {
                mem.fetched.remove(item);
            }
        }
        if !frames.is_empty() {
            if let Some(queue) = self.mem.lock().unwrap().frames.get_mut(cid) {
                queue.retain(|f| !(f.sent && frames.contains(&f.item)));
            }
        }
    }

    pub fn gateways_seen(&self, cid: &str) -> Vec<(u16, GatewayRow)> {
        let mem = self.mem.lock().unwrap();
        let mut v: Vec<(u16, GatewayRow)> = mem.gateways.iter().filter(|((c, _), _)| c == cid).map(|((_, g), r)| (*g, r.clone())).collect();
        v.sort_by_key(|(g, _)| *g);
        v
    }

    /// Marks a gateway's sync as carried, unless it synced again since
    /// `seen_sync_ms` (that newer one hasn't been carried yet).
    pub fn clear_fresh(&self, cid: &str, gateway: u16, seen_sync_ms: i64) {
        if let Some(row) = self.mem.lock().unwrap().gateways.get_mut(&(cid.to_string(), gateway)) {
            if row.last_sync_ms == seen_sync_ms {
                row.fresh = false;
            }
        }
    }

    /// Deletes this competition's punches, frames and queued commands (the
    /// gateways keep syncing); returns how many punches were stored.
    pub fn clear(&self, cid: &str) -> usize {
        let items = self.items(cid);
        let deleted = self.db.lock().unwrap().execute("DELETE FROM punches WHERE cid = ?1", [cid]).unwrap_or(0);
        let mut mem = self.mem.lock().unwrap();
        for item in items {
            mem.fetched.remove(&item);
        }
        mem.frames.remove(cid);
        mem.outbox.retain(|(c, _), _| c != cid);
        deleted
    }

    /// (stored punches, of which not yet fetched by the local server).
    pub fn counts(&self, cid: &str) -> (usize, usize) {
        let items = self.items(cid);
        let mem = self.mem.lock().unwrap();
        (items.len(), items.iter().filter(|i| !mem.fetched.contains(i)).count())
    }

    fn items(&self, cid: &str) -> Vec<u64> {
        let db = self.db.lock().unwrap();
        let Ok(mut stmt) = db.prepare("SELECT item FROM punches WHERE cid = ?1") else { return Vec::new() };
        let rows = stmt.query_map([cid], |r| r.get::<_, i64>(0).map(|i| i as u64));
        rows.map(|r| r.filter_map(Result::ok).collect()).unwrap_or_default()
    }

    /// Drops punches nobody fetched for 30 days and expired frames, then
    /// forgets IDs with nothing stored and no sync for 30 days.
    pub fn forget_idle(&self, now_ms: i64) -> usize {
        let _ = self.db.lock().unwrap().execute("DELETE FROM punches WHERE received_ms < ?1", [now_ms - PUNCH_RETENTION_MS]);
        for queue in self.mem.lock().unwrap().frames.values_mut() {
            queue.retain(|f| now_ms - f.received_ms < FRAME_TTL_MS);
        }
        let with_punches: HashSet<String> = {
            let db = self.db.lock().unwrap();
            let Ok(mut stmt) = db.prepare("SELECT DISTINCT cid FROM punches") else { return 0 };
            let rows = stmt.query_map([], |r| r.get::<_, String>(0));
            rows.map(|r| r.filter_map(Result::ok).collect()).unwrap_or_default()
        };
        let mut mem = self.mem.lock().unwrap();
        let idle: Vec<String> = mem
            .ids
            .iter()
            .filter(|cid| !with_punches.contains(*cid))
            .filter(|cid| mem.frames.get(*cid).is_none_or(|f| f.is_empty()))
            .filter(|cid| mem.gateways.iter().filter(|((c, _), _)| c == *cid).all(|(_, g)| now_ms - g.last_sync_ms >= IDLE_FORGET_MS))
            .cloned()
            .collect();
        for cid in &idle {
            mem.ids.remove(cid);
            mem.gateways.retain(|(c, _), _| c != cid);
            mem.frames.remove(cid);
            mem.outbox.retain(|(c, _), _| c != cid);
        }
        idle.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loc_gateway_core::relay::OutboxEntry;
    use loc_gateway_core::sync::{GatewayCommand, OutCommand, QueuedPunch, RelayedFrame, SyncRequest};

    const NOW: i64 = 1_765_219_445_000;

    fn punch(seq: u64, hex: &str) -> QueuedPunch {
        QueuedPunch { seq, src: 10, rssi: Some(-90), age_ms: 1000, hex: hex.into() }
    }

    fn req(gateway: u16, punches: usize) -> SyncRequest {
        SyncRequest {
            gateway,
            version: "0.6.0".into(),
            battery_pct: Some(80),
            punches: (0..punches as u64).map(|i| punch(i + 1, "01")).collect(),
            frames: vec![],
            last_command: 3,
            epoch: Some(9),
        }
    }

    fn tiny(per_id: usize, total: usize, ids: usize) -> Store {
        Store::with_limits(Limits { per_id_punches: per_id, total_punches: total, ids, frames_per_id: 1000, ..Limits::default() })
    }

    fn temp_db(name: &str) -> std::path::PathBuf {
        let base = std::env::var("CLAUDE_JOB_DIR").map(|d| std::path::PathBuf::from(d).join("tmp")).unwrap_or_else(|_| std::env::temp_dir());
        let dir = base.join(format!("loc-relay-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("relay.db")
    }

    #[test]
    fn punch_saved_once() {
        let s = Store::open_memory();
        assert_eq!(s.save_punches("c", 1, &[punch(7, "aa")], NOW), vec![Saved::New]);
        assert_eq!(s.save_punches("c", 1, &[punch(7, "aa")], NOW), vec![Saved::Already]);
        assert_eq!(s.save_punches("c", 1, &[punch(7, "bb")], NOW), vec![Saved::New], "same seq, another punch: the gateway's queue restarted");
        assert_eq!(s.counts("c").0, 2);
    }

    #[test]
    fn per_id_cap_refuses() {
        let s = tiny(2, 100, 10);
        let r = s.save_punches("c", 1, &[punch(1, "01"), punch(2, "02"), punch(3, "03")], NOW);
        assert_eq!(r, vec![Saved::New, Saved::New, Saved::Full]);
        assert_eq!(s.save_punches("other", 1, &[punch(1, "01")], NOW), vec![Saved::New], "another ID has its own room");
    }

    #[test]
    fn total_cap_refuses() {
        let s = tiny(100, 2, 10);
        s.save_punches("a", 1, &[punch(1, "01")], NOW);
        s.save_punches("b", 1, &[punch(1, "01")], NOW);
        assert_eq!(s.save_punches("c", 1, &[punch(1, "01")], NOW), vec![Saved::Full]);
    }

    #[test]
    fn a_batch_is_one_transaction() {
        let s = tiny(3, 100, 10);
        let r = s.save_punches("c", 1, &(1..=5).map(|i| punch(i, &format!("0{i}"))).collect::<Vec<_>>(), NOW);
        assert_eq!(r, vec![Saved::New, Saved::New, Saved::New, Saved::Full, Saved::Full]);
        assert_eq!(s.counts("c").0, 3, "the ones under the cap were saved");
    }

    #[test]
    fn id_limit_refuses_new_id_but_keeps_existing() {
        let s = tiny(10, 100, 2);
        assert!(s.touch_gateway("a", 1, &req(1, 0), NOW).is_ok());
        assert!(s.touch_gateway("b", 1, &req(1, 0), NOW).is_ok());
        assert!(s.touch_gateway("c", 1, &req(1, 0), NOW).is_err());
        assert!(s.touch_gateway("a", 2, &req(2, 0), NOW).is_ok(), "an existing ID can add gateways");
    }

    #[test]
    fn touch_records_the_gateway_and_marks_it_fresh() {
        let s = Store::open_memory();
        s.touch_gateway("c", 1, &req(1, 3), NOW).unwrap();
        let g = s.gateways_seen("c");
        assert_eq!(g.len(), 1);
        let row = &g[0].1;
        assert_eq!((g[0].0, row.queued, row.last_command, row.epoch, row.battery_pct, row.fresh), (1, 3, 3, Some(9), Some(80), true));
        s.clear_fresh("c", 1, NOW);
        assert!(!s.gateways_seen("c")[0].1.fresh);
        assert!(s.gateways_seen("other").is_empty());
    }

    #[test]
    fn pending_is_oldest_first_with_growing_age_and_marks_pulled() {
        let s = Store::open_memory();
        s.save_punches("c", 1, &[punch(1, "01"), punch(2, "02")], NOW);
        assert_eq!(s.counts("c"), (2, 2));
        let p = s.pending("c", 10, NOW + 4000);
        assert_eq!(p.iter().map(|(_, p)| p.seq).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(p[0].1.age_ms, 1000 + 4000, "the gateway's age plus the time it waited here");
        assert_eq!(s.counts("c"), (2, 0), "all fetched now, none confirmed");
        assert_eq!(s.pending("c", 1, NOW).len(), 1, "max respected");
    }

    #[test]
    fn confirm_only_deletes_own_ids_items() {
        let s = Store::open_memory();
        s.save_punches("a", 1, &[punch(1, "01")], NOW);
        s.save_punches("b", 1, &[punch(1, "01")], NOW);
        let a = s.pending("a", 10, NOW)[0].1.item;
        let b = s.pending("b", 10, NOW)[0].1.item;
        assert_ne!(a, b, "item numbers are unique across IDs");
        s.confirm("a", &[b], &[]);
        assert_eq!(s.counts("b").0, 1, "a can't delete b's punch by naming its item");
        s.confirm("a", &[a], &[]);
        assert_eq!(s.counts("a").0, 0);
    }

    #[test]
    fn frames_keep_newest_1000_and_expire_after_10_minutes() {
        let s = Store::open_memory();
        let frames: Vec<RelayedFrame> = (0..1200u32).map(|i| RelayedFrame { src: 10, rssi: None, age_ms: 0, hex: format!("{i:04x}") }).collect();
        s.save_frames("c", 1, &frames, NOW);
        let got = s.take_frames("c", NOW);
        assert_eq!(got.len(), 1000);
        assert_eq!(got[0].1.hex, format!("{:04x}", 200), "the oldest 200 were dropped");
        assert!(s.take_frames("c", NOW).is_empty(), "delivered once");
        s.save_frames("c", 1, &[RelayedFrame { src: 10, rssi: None, age_ms: 0, hex: "ff".into() }], NOW);
        assert!(s.take_frames("c", NOW + 11 * 60_000).is_empty(), "older than 10 minutes");
    }

    #[test]
    fn outbox_gateway_commands_are_handed_out_once_and_merged() {
        let s = Store::open_memory();
        let entry = |cmds: Vec<GatewayCommand>| OutboxEntry {
            gateway: 1,
            commands: vec![OutCommand { id: 4, dest: 10, hex: "01".into() }],
            gateway_cmds: cmds,
            epoch: 5,
            latest_command: 4,
            unix_ms: NOW,
            utc_offset_s: 3600,
        };
        s.touch_gateway("c", 1, &req(1, 0), NOW).unwrap();
        s.put_outbox("c", &entry(vec![GatewayCommand::Reboot]));
        s.put_outbox("c", &entry(vec![GatewayCommand::TxPower { dbm: 14 }]));
        let first = s.take_outbox("c", 1).unwrap();
        assert_eq!(first.gateway_cmds, vec![GatewayCommand::Reboot, GatewayCommand::TxPower { dbm: 14 }], "undelivered ones are kept");
        let second = s.take_outbox("c", 1).unwrap();
        assert!(second.gateway_cmds.is_empty(), "handed out once");
        assert_eq!(second.commands.len(), 1, "commands stay until replaced");
        assert!(s.take_outbox("other", 1).is_none());
    }

    #[test]
    fn clear_removes_one_ids_data_only() {
        let s = Store::open_memory();
        s.save_punches("a", 1, &[punch(1, "01"), punch(2, "02")], NOW);
        s.save_punches("b", 1, &[punch(1, "01")], NOW);
        s.touch_gateway("a", 1, &req(1, 0), NOW).unwrap();
        s.save_frames("a", 1, &[RelayedFrame { src: 1, rssi: None, age_ms: 0, hex: "aa".into() }], NOW);
        assert_eq!(s.clear("a"), 2);
        assert_eq!(s.counts("a").0, 0);
        assert!(s.take_frames("a", NOW).is_empty());
        assert_eq!(s.counts("b").0, 1);
        assert_eq!(s.gateways_seen("a").len(), 1, "the gateway keeps working");
    }

    #[test]
    fn forget_idle_keeps_ids_with_data() {
        let s = Store::open_memory();
        s.touch_gateway("idle", 1, &req(1, 0), NOW).unwrap();
        s.touch_gateway("busy", 1, &req(1, 0), NOW).unwrap();
        s.save_punches("busy", 1, &[punch(1, "01")], NOW);
        let later = NOW + 31 * 24 * 3600 * 1000;
        s.save_punches("busy", 1, &[punch(2, "02")], later - 1000); // a recent punch keeps the ID
        assert_eq!(s.forget_idle(later), 1);
        assert!(s.gateways_seen("idle").is_empty());
        assert_eq!(s.gateways_seen("busy").len(), 1);
        assert_eq!(s.forget_idle(NOW + 3600 * 1000), 0, "recent ones stay");
    }

    #[test]
    fn hostile_strings_are_data_not_sql() {
        let s = Store::open_memory();
        let evil = "'); DROP TABLE punches; --";
        assert_eq!(s.save_punches("c", 1, &[punch(1, evil)], NOW), vec![Saved::New]);
        assert_eq!(s.save_punches("c", 1, &[punch(1, evil)], NOW), vec![Saved::Already]);
        let got = s.pending("c", 10, NOW);
        assert_eq!(got[0].1.hex, evil, "stored and returned literally");
        // Even an ID that would never pass validation can't alter the query.
        assert_eq!(s.counts("x' OR '1'='1").0, 0);
        assert_eq!(s.clear("x' OR '1'='1"), 0);
        assert_eq!(s.counts("c").0, 1, "nothing else was touched");
    }

    #[test]
    fn a_newer_sync_stays_fresh() {
        let s = Store::open_memory();
        s.touch_gateway("c", 1, &req(1, 0), NOW).unwrap();
        s.touch_gateway("c", 1, &req(1, 0), NOW + 1000).unwrap(); // synced again while a pull was running
        s.clear_fresh("c", 1, NOW); // the pull had seen the first sync only
        assert!(s.gateways_seen("c")[0].1.fresh, "the newer sync hasn't been carried yet");
        s.clear_fresh("c", 1, NOW + 1000);
        assert!(!s.gateways_seen("c")[0].1.fresh);
    }

    #[test]
    fn too_many_gateways_for_one_id_are_refused() {
        let s = Store::with_limits(Limits { gateways_per_id: 2, ..Limits::default() });
        assert!(s.touch_gateway("c", 1, &req(1, 0), NOW).is_ok());
        assert!(s.touch_gateway("c", 2, &req(2, 0), NOW).is_ok());
        assert_eq!(s.touch_gateway("c", 3, &req(3, 0), NOW), Err(Refused::Gateways));
        assert!(s.touch_gateway("c", 1, &req(1, 0), NOW).is_ok(), "known ones keep syncing");
        assert!(s.touch_gateway("d", 3, &req(3, 0), NOW).is_ok(), "another ID has its own room");
    }

    #[test]
    fn an_outbox_is_only_kept_for_gateways_seen_and_is_capped() {
        let s = Store::open_memory();
        let entry = |gw: u16, n: usize| OutboxEntry {
            gateway: gw,
            commands: (0..300).map(|i| OutCommand { id: i, dest: 10, hex: "01".into() }).collect(),
            gateway_cmds: vec![GatewayCommand::Reboot; n],
            epoch: 5,
            latest_command: 4,
            unix_ms: NOW,
            utc_offset_s: 0,
        };
        s.put_outbox("never-synced", &entry(1, 1));
        assert!(s.take_outbox("never-synced", 1).is_none(), "a pull can't create state for an ID or gateway");
        s.touch_gateway("c", 1, &req(1, 0), NOW).unwrap();
        for _ in 0..50 {
            s.put_outbox("c", &entry(1, 5));
        }
        let got = s.take_outbox("c", 1).unwrap();
        assert_eq!(got.commands.len(), 100, "capped");
        assert_eq!(got.gateway_cmds.len(), 16, "capped, repeated pushes don't pile up");
    }

    #[test]
    fn old_punches_and_idle_ids_are_forgotten() {
        let s = Store::open_memory();
        s.save_punches("old", 1, &[punch(1, "01")], NOW);
        s.save_punches("fresh", 1, &[punch(1, "01")], NOW + 29 * 24 * 3600 * 1000);
        s.save_frames("frames-only", 1, &[RelayedFrame { src: 1, rssi: None, age_ms: 0, hex: "aa".into() }], NOW);
        s.touch_gateway("frames-only", 1, &req(1, 0), NOW).unwrap();
        let later = NOW + 31 * 24 * 3600 * 1000;
        assert!(s.forget_idle(later) >= 2, "the old punches' ID and the frames-only ID go");
        assert_eq!(s.counts("old").0, 0, "unfetched punches older than 30 days are dropped");
        assert_eq!(s.counts("fresh").0, 1, "younger ones stay");
        // The freed IDs can be used again at the ID limit.
        let t = Store::with_limits(Limits { ids: 1, ..Limits::default() });
        t.save_punches("a", 1, &[punch(1, "01")], NOW);
        assert_eq!(t.touch_gateway("b", 1, &req(1, 0), NOW), Err(Refused::Ids));
        t.forget_idle(later);
        assert!(t.touch_gateway("b", 1, &req(1, 0), later).is_ok(), "no permanent lockout");
    }

    #[test]
    fn valid_competition_rules() {
        for ok in ["spring-cup", "a.b_c-1", &"x".repeat(64), "Vårcupen", "ä"] {
            assert!(valid_competition(ok), "{ok}");
        }
        for bad in ["", &"x".repeat(65), "a b", "a/b", "é", "a\n"] {
            assert!(!valid_competition(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_sync_without_punches_touches_no_disk() {
        let path = temp_db("nodisk");
        let s = Store::open(&path).unwrap();
        s.save_punches("c", 1, &[punch(1, "01")], NOW);
        let wal = std::path::PathBuf::from(format!("{}-wal", path.display()));
        let snapshot = || (std::fs::read(&path).unwrap(), std::fs::read(&wal).unwrap_or_default());
        let before = snapshot();
        s.save_punches("c", 1, &[], NOW);
        s.touch_gateway("c", 1, &req(1, 0), NOW).unwrap();
        s.save_frames("c", 1, &[], NOW);
        s.take_outbox("c", 1);
        s.gateways_seen("c");
        assert!(before == snapshot(), "no write reached the database files");
    }

    #[test]
    fn punches_survive_reopen() {
        let path = temp_db("reopen");
        {
            let s = Store::open(&path).unwrap();
            s.save_punches("c", 1, &[punch(1, "01"), punch(2, "02")], NOW);
            s.touch_gateway("c", 1, &req(1, 0), NOW).unwrap();
        }
        let s = Store::open(&path).unwrap();
        assert_eq!(s.counts("c").0, 2);
        assert!(s.gateways_seen("c").is_empty(), "health is in memory only");
        assert_eq!(s.save_punches("c", 1, &[punch(1, "01")], NOW), vec![Saved::Already]);
    }

    /// `cargo test -p loc-relay --release -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_punch_throughput() {
        let path = temp_db("bench");
        let s = Store::open(&path).unwrap();
        let start = std::time::Instant::now();
        let mut n = 0u64;
        for batch in 0..2000u64 {
            let cid = format!("comp-{}", batch % 1000);
            let ps: Vec<QueuedPunch> = (0..50).map(|i| punch(batch * 50 + i, &format!("{:030x}", batch * 50 + i))).collect();
            s.save_punches(&cid, 1, &ps, NOW);
            n += 50;
        }
        let secs = start.elapsed().as_secs_f64();
        println!("saved {n} punches in {secs:.2} s: {:.0} punches/s ({:.0} batches/s)", n as f64 / secs, 2000.0 / secs);
        let start = std::time::Instant::now();
        let mut pulls = 0;
        for i in 0..5000 {
            s.pending(&format!("comp-{}", i % 1000), 200, NOW);
            pulls += 1;
        }
        println!("{:.0} pull lookups/s on {} rows / 1000 IDs", pulls as f64 / start.elapsed().as_secs_f64(), n);
    }
}
