//! The relay's logic over the store: what a gateway's sync gets, what a pull
//! returns, clearing. The competition ID is the key and the namespace.

use std::collections::BTreeMap;
use std::path::Path;

use loc_gateway_core::relay::{ClearStatus, Cleared, GatewaySeen, PullReply, PullRequest, RelayedGateway};
use loc_gateway_core::sync::{SyncReply, SyncRequest};

use crate::store::{valid_competition, GatewayRow, Refused, Saved, Store};

/// A pull returns at most this many punches.
const PULL_PUNCHES: usize = 200;
/// What a real gateway's sync never exceeds (it sends at most 50 punches).
const MAX_PUNCHES_PER_SYNC: usize = 100;
const MAX_FRAMES_PER_SYNC: usize = 200;
/// A LoRa frame is at most 255 bytes: 510 hex characters.
const MAX_HEX: usize = 510;
const MAX_VERSION: usize = 32;

fn valid_hex(s: &str) -> bool {
    !s.is_empty() && s.len() <= MAX_HEX && s.len() % 2 == 0 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn check_sync(req: &SyncRequest) -> Result<(), RelayError> {
    let bad = |what: &str| Err(RelayError::BadRequest(what.to_string()));
    if req.version.len() > MAX_VERSION {
        return bad("version too long");
    }
    if req.punches.len() > MAX_PUNCHES_PER_SYNC || req.frames.len() > MAX_FRAMES_PER_SYNC {
        return bad("too many punches or frames in one sync");
    }
    if req.punches.iter().any(|p| !valid_hex(&p.hex)) || req.frames.iter().any(|f| !valid_hex(&f.hex)) {
        return bad("a punch or frame isn't hex of a LoRa frame's size");
    }
    Ok(())
}

/// Logged at most every 10 minutes: the relay is at its limit of IDs.
fn warn_id_limit(now_ms: i64) {
    static LAST: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(i64::MIN);
    let last = LAST.load(std::sync::atomic::Ordering::Relaxed);
    if last == i64::MIN || now_ms - last > 600_000 {
        LAST.store(now_ms, std::sync::atomic::Ordering::Relaxed);
        log::warn!("the relay is at its limit of competition IDs: new IDs are refused (IDs with nothing stored are forgotten after 30 days)");
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayError {
    /// Not a valid competition ID.
    BadKey,
    /// A new competition ID beyond the relay's limit.
    TooManyCompetitions,
    /// A sync a real gateway never sends (bad hex, oversized fields, too many gateways).
    BadRequest(String),
}

pub struct Relay {
    store: Store,
    /// Identifies this relay start: what a gateway is told until the local
    /// server has pushed its own epoch.
    epoch: u64,
}

/// A server's epoch is milliseconds at its start (far below 2^62); the
/// relay's own epoch is in the range above, so the two are never equal.
const RELAY_EPOCH_BIT: u64 = 1 << 62;

fn now_epoch(now_ms: i64) -> u64 {
    now_ms.max(1) as u64 | RELAY_EPOCH_BIT
}

impl Relay {
    pub fn open(path: &Path) -> anyhow::Result<Relay> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.as_millis() as i64);
        Self::open_at(path, now)
    }

    /// `open` with an explicit start time (the relay epoch).
    pub fn open_at(path: &Path, now_ms: i64) -> anyhow::Result<Relay> {
        Ok(Relay { store: Store::open(path)?, epoch: now_epoch(now_ms) })
    }

    pub fn open_memory() -> Relay {
        Relay::with_store(Store::open_memory())
    }

    pub fn with_store(store: Store) -> Relay {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.as_millis() as i64);
        // Tests open several relays at the same instant: keep epochs distinct.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Relay { store, epoch: now_epoch(now) + NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) }
    }

    fn key(cid: &str) -> Result<(), RelayError> {
        valid_competition(cid).then_some(()).ok_or(RelayError::BadKey)
    }

    /// A gateway's `POST /gateway/sync`: what it brought is saved before the
    /// reply confirms it; the rest of the reply is what the local server left
    /// for it.
    pub fn sync(&self, cid: &str, req: SyncRequest, now_ms: i64) -> Result<SyncReply, RelayError> {
        Self::key(cid)?;
        check_sync(&req)?;
        let gw = req.gateway;
        self.store.touch_gateway(cid, gw, &req, now_ms).map_err(|refused| match refused {
            Refused::Ids => {
                warn_id_limit(now_ms);
                RelayError::TooManyCompetitions
            }
            Refused::Gateways => RelayError::BadRequest("too many gateways for this competition ID".into()),
        })?;
        let saved = self.store.save_punches(cid, gw, &req.punches, now_ms);
        // A seq is confirmed only if every punch the gateway sent under it
        // is saved (or already was): it deletes its copy on this word.
        let mut stored: Vec<u64> = Vec::new();
        let mut refused: Vec<u64> = Vec::new();
        for (p, s) in req.punches.iter().zip(saved) {
            match s {
                Saved::New | Saved::Already => {
                    if !stored.contains(&p.seq) {
                        stored.push(p.seq);
                    }
                }
                Saved::Full => refused.push(p.seq),
            }
        }
        stored.retain(|q| !refused.contains(q));
        self.store.save_frames(cid, gw, &req.frames, now_ms);
        let reply = match self.store.take_outbox(cid, gw) {
            Some(o) => SyncReply {
                stored,
                commands: o.commands,
                gateway: o.gateway_cmds,
                unix_ms: o.unix_ms,
                utc_offset_s: o.utc_offset_s,
                epoch: o.epoch,
                latest_command: o.latest_command,
            },
            None => SyncReply { stored, commands: Vec::new(), gateway: Vec::new(), unix_ms: now_ms, utc_offset_s: 0, epoch: self.epoch, latest_command: 0 },
        };
        Ok(reply)
    }

    /// The local server's `POST /relay/pull`.
    pub fn pull(&self, cid: &str, req: PullRequest, now_ms: i64) -> Result<PullReply, RelayError> {
        Self::key(cid)?;
        self.store.confirm(cid, &req.confirm_punches, &req.confirm_frames);
        for entry in &req.outbox {
            self.store.put_outbox(cid, entry);
        }
        let mut by_gateway: BTreeMap<u16, (Vec<_>, Vec<_>)> = BTreeMap::new();
        for (gw, p) in self.store.pending(cid, PULL_PUNCHES, now_ms) {
            by_gateway.entry(gw).or_default().0.push(p);
        }
        for (gw, f) in self.store.take_frames(cid, now_ms) {
            by_gateway.entry(gw).or_default().1.push(f);
        }
        let seen = self.store.gateways_seen(cid);
        for (gw, row) in &seen {
            if row.fresh {
                by_gateway.entry(*gw).or_default();
            }
        }
        let mut gateways = Vec::new();
        for (gw, (punches, frames)) in by_gateway {
            let row = seen.iter().find(|(g, _)| *g == gw).map(|(_, r)| r.clone()).unwrap_or(GatewayRow {
                version: String::new(),
                battery_pct: None,
                queued: 0,
                last_command: 0,
                epoch: None,
                last_sync_ms: 0,
                fresh: false,
            });
            let row_seen_ms = row.last_sync_ms;
            gateways.push(RelayedGateway {
                gateway: gw,
                version: row.version,
                battery_pct: row.battery_pct,
                queued: row.queued,
                last_command: row.last_command,
                // The relay's own epoch isn't the server's: tell the hub nothing.
                // Any relay epoch (this start's or an earlier one's) isn't the server's.
                epoch: row.epoch.filter(|e| e & RELAY_EPOCH_BIT == 0),
                fresh: row.fresh,
                punches,
                frames,
            });
            if row_seen_ms != 0 {
                self.store.clear_fresh(cid, gw, row_seen_ms);
            }
        }
        Ok(PullReply { gateways })
    }

    pub fn clear(&self, cid: &str) -> Result<Cleared, RelayError> {
        Self::key(cid)?;
        Ok(Cleared { punches: self.store.clear(cid) })
    }

    pub fn clear_status(&self, cid: &str, now_ms: i64) -> Result<ClearStatus, RelayError> {
        Self::key(cid)?;
        let (punches, unfetched) = self.store.counts(cid);
        let gateways = self
            .store
            .gateways_seen(cid)
            .into_iter()
            .map(|(gateway, row)| GatewaySeen { gateway, last_sync_secs_ago: (now_ms - row.last_sync_ms).max(0) as u64 / 1000 })
            .collect();
        Ok(ClearStatus { punches, unfetched, gateways })
    }

    pub fn forget_idle(&self, now_ms: i64) -> usize {
        self.store.forget_idle(now_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Limits, Store};
    use loc_gateway_core::relay::OutboxEntry;
    use loc_gateway_core::sync::{GatewayCommand, OutCommand, QueuedPunch, RelayedFrame, SyncRequest};

    const NOW: i64 = 1_765_219_445_000;

    fn sync_req(gateway: u16, punches: &[(u64, &str)], last_command: u64, epoch: Option<u64>) -> SyncRequest {
        SyncRequest {
            gateway,
            version: "0.6.0".into(),
            battery_pct: Some(80),
            punches: punches.iter().map(|(seq, hex)| QueuedPunch { seq: *seq, src: 10, rssi: Some(-90), age_ms: 500, hex: hex.to_string() }).collect(),
            frames: vec![],
            last_command,
            epoch,
        }
    }

    fn outbox(gateway: u16, cmds: Vec<GatewayCommand>) -> OutboxEntry {
        OutboxEntry {
            gateway,
            commands: vec![OutCommand { id: 4, dest: 10, hex: "434647".into() }],
            gateway_cmds: cmds,
            epoch: 77,
            latest_command: 4,
            unix_ms: NOW,
            utc_offset_s: 3600,
        }
    }

    fn temp_db(name: &str) -> std::path::PathBuf {
        let base = std::env::var("CLAUDE_JOB_DIR").map(|d| std::path::PathBuf::from(d).join("tmp")).unwrap_or_else(|_| std::env::temp_dir());
        let dir = base.join(format!("loc-relay-relay-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("relay.db")
    }

    #[test]
    fn resent_punch_is_stored_once_and_confirmed_again() {
        let r = Relay::open_memory();
        let first = r.sync("spring-cup", sync_req(1, &[(7, "aa")], 0, None), NOW).unwrap();
        assert_eq!(first.stored, vec![7]);
        // The reply was lost: the gateway sends seq 7 again.
        let again = r.sync("spring-cup", sync_req(1, &[(7, "aa")], 0, None), NOW + 1000).unwrap();
        assert_eq!(again.stored, vec![7]);
        let pulled = r.pull("spring-cup", PullRequest::default(), NOW + 2000).unwrap();
        assert_eq!(pulled.gateways[0].punches.len(), 1, "one row");
    }

    #[test]
    fn unsaved_punch_is_not_confirmed() {
        let r = Relay::with_store(Store::with_limits(Limits { per_id_punches: 1, total_punches: 10, ids: 10, frames_per_id: 10, ..Limits::default() }));
        let reply = r.sync("c", sync_req(1, &[(1, "01"), (2, "02")], 0, None), NOW).unwrap();
        assert_eq!(reply.stored, vec![1], "seq 2 didn't fit: the gateway keeps it");
        let pulled = r.pull("c", PullRequest::default(), NOW).unwrap();
        assert_eq!(pulled.gateways[0].punches.len(), 1);
    }

    #[test]
    fn caps_refuse_without_confirming() {
        let r = Relay::with_store(Store::with_limits(Limits { per_id_punches: 100, total_punches: 2, ids: 10, frames_per_id: 10, ..Limits::default() }));
        r.sync("a", sync_req(1, &[(1, "01")], 0, None), NOW).unwrap();
        r.sync("b", sync_req(1, &[(1, "01")], 0, None), NOW).unwrap();
        let reply = r.sync("c", sync_req(1, &[(1, "01")], 0, None), NOW).unwrap();
        assert!(reply.stored.is_empty());
        assert!(r.pull("c", PullRequest::default(), NOW).unwrap().gateways.iter().all(|g| g.punches.is_empty()));
        let tiny = Relay::with_store(Store::with_limits(Limits { per_id_punches: 10, total_punches: 10, ids: 1, frames_per_id: 10, ..Limits::default() }));
        tiny.sync("a", sync_req(1, &[], 0, None), NOW).unwrap();
        assert_eq!(tiny.sync("b", sync_req(1, &[(1, "01")], 0, None), NOW).unwrap_err(), RelayError::TooManyCompetitions);
        assert_eq!(tiny.pull("b", PullRequest::default(), NOW).unwrap().gateways.len(), 0, "nothing was stored for the refused ID");
    }

    #[test]
    fn competitions_are_isolated() {
        let r = Relay::open_memory();
        r.sync("a", sync_req(1, &[(1, "aa")], 0, None), NOW).unwrap();
        r.sync("b", sync_req(1, &[(1, "bb")], 0, None), NOW).unwrap();
        let a = r.pull("a", PullRequest::default(), NOW).unwrap();
        assert_eq!(a.gateways.len(), 1);
        assert_eq!(a.gateways[0].punches.len(), 1);
        assert_eq!(a.gateways[0].punches[0].hex, "aa");
        // b's outbox never reaches a's gateway, and a can't confirm b's items.
        r.pull("b", PullRequest { outbox: vec![outbox(1, vec![GatewayCommand::Reboot])], ..Default::default() }, NOW).unwrap();
        let reply = r.sync("a", sync_req(1, &[], 0, None), NOW).unwrap();
        assert!(reply.commands.is_empty() && reply.gateway.is_empty());
        let b_item = r.pull("b", PullRequest::default(), NOW).unwrap().gateways[0].punches[0].item;
        r.pull("a", PullRequest { confirm_punches: vec![b_item], ..Default::default() }, NOW).unwrap();
        assert_eq!(r.pull("b", PullRequest::default(), NOW).unwrap().gateways[0].punches.len(), 1);
    }

    #[test]
    fn pull_returns_unconfirmed_until_confirmed() {
        let r = Relay::open_memory();
        r.sync("c", sync_req(1, &[(1, "01"), (2, "02")], 0, None), NOW).unwrap();
        let first = r.pull("c", PullRequest::default(), NOW).unwrap();
        let items: Vec<u64> = first.gateways[0].punches.iter().map(|p| p.item).collect();
        assert_eq!(items.len(), 2);
        let second = r.pull("c", PullRequest::default(), NOW).unwrap();
        assert_eq!(second.gateways[0].punches.len(), 2, "still there: not confirmed");
        let third = r.pull("c", PullRequest { confirm_punches: vec![items[0]], ..Default::default() }, NOW).unwrap();
        assert_eq!(third.gateways[0].punches.iter().map(|p| p.seq).collect::<Vec<_>>(), vec![2]);
    }

    #[test]
    fn a_pull_returns_at_most_200_punches() {
        let r = Relay::open_memory();
        let punches: Vec<(u64, String)> = (1..=50).map(|i| (i, format!("{i:02x}"))).collect();
        for batch in 0..6 {
            let list: Vec<(u64, &str)> = punches.iter().map(|(s, h)| (s + batch * 50, h.as_str())).collect();
            let list: Vec<(u64, String)> = list.iter().map(|(s, h)| (*s, format!("{h}{batch:02x}"))).collect();
            let refs: Vec<(u64, &str)> = list.iter().map(|(s, h)| (*s, h.as_str())).collect();
            r.sync("c", sync_req(1, &refs, 0, None), NOW).unwrap();
        }
        let got: usize = r.pull("c", PullRequest::default(), NOW).unwrap().gateways.iter().map(|g| g.punches.len()).sum();
        assert_eq!(got, 200);
    }

    #[test]
    fn outbox_roundtrip() {
        let r = Relay::open_memory();
        let before = r.sync("c", sync_req(1, &[], 0, None), NOW).unwrap();
        assert!(before.commands.is_empty() && before.gateway.is_empty());
        assert_eq!((before.latest_command, before.utc_offset_s), (0, 0));
        assert!(before.epoch >= 1, "the relay's own epoch until the local server pushes one");
        r.pull("c", PullRequest { outbox: vec![outbox(1, vec![GatewayCommand::Reboot])], ..Default::default() }, NOW).unwrap();
        let reply = r.sync("c", sync_req(1, &[], 0, Some(before.epoch)), NOW + 1000).unwrap();
        assert_eq!(reply.commands.len(), 1);
        assert_eq!((reply.epoch, reply.latest_command, reply.unix_ms, reply.utc_offset_s), (77, 4, NOW, 3600));
        assert_eq!(reply.gateway, vec![GatewayCommand::Reboot]);
        let next = r.sync("c", sync_req(1, &[], 0, Some(77)), NOW + 2000).unwrap();
        assert!(next.gateway.is_empty(), "gateway-only commands are handed out once");
        assert_eq!(next.commands.len(), 1, "the command list stays until the local server replaces it");
    }

    #[test]
    fn the_relays_own_epoch_is_not_passed_on_as_the_servers() {
        let r = Relay::open_memory();
        let first = r.sync("c", sync_req(1, &[], 0, None), NOW).unwrap();
        // The gateway echoes the epoch it was given: the relay's own.
        r.sync("c", sync_req(1, &[], 0, Some(first.epoch)), NOW + 1000).unwrap();
        let pulled = r.pull("c", PullRequest { outbox: vec![outbox(1, vec![])], ..Default::default() }, NOW + 1500).unwrap();
        assert_eq!(pulled.gateways[0].epoch, None, "the hub should see a fresh gateway");
        // Later the gateway echoes the server's epoch (77).
        r.sync("c", sync_req(1, &[], 4, Some(77)), NOW + 2000).unwrap();
        let pulled = r.pull("c", PullRequest::default(), NOW + 2500).unwrap();
        assert_eq!((pulled.gateways[0].epoch, pulled.gateways[0].last_command), (Some(77), 4));
    }

    #[test]
    fn the_relays_epoch_can_never_equal_a_servers() {
        // A server's epoch is milliseconds at its start (< 2^62); the relay's
        // own epoch lives in a range above that, so the relay can always tell
        // "the gateway still holds my epoch" from "it holds the server's".
        let r = Relay::open_memory();
        let reply = r.sync("c", sync_req(1, &[], 0, None), NOW).unwrap();
        assert!(reply.epoch >= 1 << 62, "{}", reply.epoch);
        let path = temp_db("epochrange");
        let reply = Relay::open_at(&path, NOW).unwrap().sync("c", sync_req(1, &[], 0, None), NOW).unwrap();
        assert!(reply.epoch >= 1 << 62);
        // Even if the server's epoch equals the relay's start time in ms:
        let r = Relay::open_at(&temp_db("same"), NOW).unwrap();
        r.sync("c", sync_req(1, &[], 0, None), NOW).unwrap();
        r.sync("c", sync_req(1, &[], 4, Some(NOW as u64)), NOW + 1000).unwrap();
        let pulled = r.pull("c", PullRequest::default(), NOW + 1500).unwrap();
        assert_eq!(pulled.gateways[0].epoch, Some(NOW as u64), "the server's epoch is passed on");
    }

    #[test]
    fn bad_input_is_refused_before_it_is_stored() {
        let r = Relay::open_memory();
        let punch_with = |hex: &str| sync_req(1, &[(1, hex)], 0, None);
        for bad in ["zz", "abc", "", &"ab".repeat(256)] {
            assert!(matches!(r.sync("c", punch_with(bad), NOW), Err(RelayError::BadRequest(_))), "{bad:?}");
        }
        let mut long_version = sync_req(1, &[], 0, None);
        long_version.version = "v".repeat(33);
        assert!(matches!(r.sync("c", long_version, NOW), Err(RelayError::BadRequest(_))));
        let many: Vec<(u64, String)> = (0..101).map(|i| (i, format!("{i:02x}"))).collect();
        let refs: Vec<(u64, &str)> = many.iter().map(|(s, h)| (*s, h.as_str())).collect();
        assert!(matches!(r.sync("c", sync_req(1, &refs, 0, None), NOW), Err(RelayError::BadRequest(_))), "more punches than a gateway sends");
        let mut frames = sync_req(1, &[], 0, None);
        frames.frames = vec![RelayedFrame { src: 1, rssi: None, age_ms: 0, hex: "nothex".into() }];
        assert!(matches!(r.sync("c", frames, NOW), Err(RelayError::BadRequest(_))));
        let mut too_many = sync_req(1, &[], 0, None);
        too_many.frames = (0..201).map(|_| RelayedFrame { src: 1, rssi: None, age_ms: 0, hex: "aa".into() }).collect();
        assert!(matches!(r.sync("c", too_many, NOW), Err(RelayError::BadRequest(_))));
        assert_eq!(r.clear_status("c", NOW).unwrap().punches, 0, "nothing was stored");
        assert!(r.sync("c", punch_with("0a0b"), NOW).is_ok());
        assert!(r.sync("c", punch_with(&"ab".repeat(255)), NOW).is_ok(), "a 255-byte frame is the largest LoRa frame");
    }

    #[test]
    fn one_id_cannot_have_unlimited_gateways() {
        let r = Relay::with_store(Store::with_limits(Limits { gateways_per_id: 2, ..Limits::default() }));
        r.sync("c", sync_req(1, &[], 0, None), NOW).unwrap();
        r.sync("c", sync_req(2, &[], 0, None), NOW).unwrap();
        assert!(matches!(r.sync("c", sync_req(3, &[], 0, None), NOW), Err(RelayError::BadRequest(_))));
    }

    #[test]
    fn a_pull_cannot_create_state() {
        let r = Relay::with_store(Store::with_limits(Limits { ids: 1, ..Limits::default() }));
        r.pull("ghost", PullRequest { outbox: vec![outbox(1, vec![GatewayCommand::Reboot])], ..Default::default() }, NOW).unwrap();
        // The ID limit (1) is still free, and nothing was kept for the ghost.
        assert!(r.sync("real", sync_req(1, &[], 0, None), NOW).is_ok());
        r.pull("real", PullRequest { outbox: vec![outbox(7, vec![])], ..Default::default() }, NOW).unwrap();
        let reply = r.sync("real", sync_req(7, &[], 0, None), NOW).unwrap();
        assert!(reply.commands.is_empty(), "an outbox for a gateway that never synced is ignored");
    }

    #[test]
    fn any_relay_epoch_is_hidden_from_the_hub_not_just_the_current_one() {
        let r = Relay::open_memory();
        let older_relay_epoch = (1u64 << 62) | 12345;
        r.sync("c", sync_req(1, &[], 0, Some(older_relay_epoch)), NOW).unwrap();
        let pulled = r.pull("c", PullRequest::default(), NOW).unwrap();
        assert_eq!(pulled.gateways[0].epoch, None, "a previous relay start's epoch isn't a server's");
    }

    #[test]
    fn fresh_only_after_a_sync() {
        let r = Relay::open_memory();
        r.sync("c", sync_req(1, &[], 0, None), NOW).unwrap();
        let first = r.pull("c", PullRequest::default(), NOW).unwrap();
        assert_eq!((first.gateways.len(), first.gateways[0].fresh, first.gateways[0].version.as_str()), (1, true, "0.6.0"));
        let second = r.pull("c", PullRequest::default(), NOW + 1000).unwrap();
        assert!(second.gateways.is_empty(), "no sync since, nothing to carry: the gateway ages on the local server");
        r.sync("c", sync_req(1, &[(1, "01")], 0, None), NOW + 2000).unwrap();
        r.pull("c", PullRequest::default(), NOW + 2000).unwrap();
        let third = r.pull("c", PullRequest::default(), NOW + 3000).unwrap();
        assert_eq!((third.gateways.len(), third.gateways[0].fresh), (1, false), "not fresh, but its unconfirmed punch is carried");
    }

    #[test]
    fn age_grows_while_waiting() {
        let r = Relay::open_memory();
        r.sync("c", sync_req(1, &[(1, "01")], 0, None), NOW).unwrap();
        let p = &r.pull("c", PullRequest::default(), NOW + 3000).unwrap().gateways[0].punches[0];
        assert_eq!(p.age_ms, 500 + 3000);
    }

    #[test]
    fn frames_are_relayed_once() {
        let r = Relay::open_memory();
        let mut req = sync_req(1, &[], 0, None);
        req.frames = vec![RelayedFrame { src: 10, rssi: Some(-80), age_ms: 20, hex: "0a0b".into() }];
        r.sync("c", req, NOW).unwrap();
        let first = r.pull("c", PullRequest::default(), NOW).unwrap();
        let frame = &first.gateways[0].frames[0];
        assert_eq!((frame.hex.as_str(), frame.src), ("0a0b", 10));
        let second = r.pull("c", PullRequest { confirm_frames: vec![frame.item], ..Default::default() }, NOW).unwrap();
        assert!(second.gateways.iter().all(|g| g.frames.is_empty()));
    }

    #[test]
    fn clear_only_touches_its_competition() {
        let r = Relay::open_memory();
        r.sync("a", sync_req(1, &[(1, "01"), (2, "02")], 0, None), NOW).unwrap();
        r.sync("b", sync_req(1, &[(1, "01")], 0, None), NOW).unwrap();
        let status = r.clear_status("a", NOW + 5000).unwrap();
        assert_eq!((status.punches, status.unfetched), (2, 2));
        assert_eq!((status.gateways[0].gateway, status.gateways[0].last_sync_secs_ago), (1, 5));
        assert_eq!(r.clear("a").unwrap(), Cleared { punches: 2 });
        assert_eq!(r.clear_status("a", NOW).unwrap().punches, 0);
        assert_eq!(r.clear_status("b", NOW).unwrap().punches, 1);
        let reply = r.sync("a", sync_req(1, &[(3, "03")], 0, None), NOW).unwrap();
        assert_eq!(reply.stored, vec![3], "a's gateway keeps syncing after a clear");
    }

    #[test]
    fn nothing_reveals_other_ids() {
        let r = Relay::open_memory();
        r.sync("secret-event", sync_req(1, &[(1, "01")], 0, None), NOW).unwrap();
        let status = serde_json::to_string(&r.clear_status("other", NOW).unwrap()).unwrap();
        assert!(!status.contains("secret"), "{status}");
        assert_eq!(r.pull("other", PullRequest::default(), NOW).unwrap().gateways.len(), 0);
    }

    #[test]
    fn bad_ids_rejected() {
        let r = Relay::open_memory();
        for bad in ["", "a b", &"x".repeat(65)] {
            assert_eq!(r.sync(bad, sync_req(1, &[], 0, None), NOW).unwrap_err(), RelayError::BadKey, "{bad:?}");
            assert_eq!(r.pull(bad, PullRequest::default(), NOW).unwrap_err(), RelayError::BadKey);
            assert_eq!(r.clear(bad).unwrap_err(), RelayError::BadKey);
            assert_eq!(r.clear_status(bad, NOW).unwrap_err(), RelayError::BadKey);
        }
    }

    #[test]
    fn survives_reopen() {
        let path = temp_db("reopen");
        let first_epoch = {
            let r = Relay::open(&path).unwrap();
            let reply = r.sync("c", sync_req(1, &[(1, "01")], 0, None), NOW).unwrap();
            r.pull("c", PullRequest { outbox: vec![outbox(1, vec![])], ..Default::default() }, NOW).unwrap();
            reply.epoch
        };
        let r = Relay::open_at(&path, NOW + 60_000).unwrap();
        let pulled = r.pull("c", PullRequest::default(), NOW + 60_000).unwrap();
        assert_eq!(pulled.gateways[0].punches.len(), 1, "the punch is still stored");
        assert!(!pulled.gateways[0].fresh, "health is gone until the gateway syncs again");
        let reply = r.sync("c", sync_req(1, &[], 0, None), NOW + 61_000).unwrap();
        assert!(reply.commands.is_empty(), "the outbox didn't survive");
        assert_ne!(reply.epoch, first_epoch, "a new relay epoch");
    }
}
