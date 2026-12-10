//! The LoRa gateways (ESP32 or `loc-gateway` on the Pi) the server hears
//! the radio through. Each syncs over `POST /gateway/sync`
//! (loc_gateway_core::sync); the daemon loop sees them as one `Radio`.
//!
//! A gateway acks its nodes' punches itself. The daemon still "acks" a
//! relayed punch once it has stored it — that PACK never goes on air: it
//! tells the hub the punch is stored, and the next sync reply confirms it to
//! the gateway, which then deletes it. `CACK` is dropped the same way (the
//! gateway answered the node's boot report itself).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use loc_gateway_core::sync::{from_hex, to_hex, GatewayCommand, OutCommand, SyncReply, SyncRequest};
use sx127x::ReceivedPacket;

/// A gateway that synced this recently counts as connected.
const CONNECTED: Duration = Duration::from_secs(30);
/// Commands are kept this long for gateways that haven't fetched them.
const COMMAND_TTL: Duration = Duration::from_secs(60);
/// How long a sync waits for the daemon to store the punches it brought.
const STORE_WAIT: Duration = Duration::from_millis(500);
/// A punch handed to the daemon but not stored (a store error) is offered
/// again after this.
const RETRY: Duration = Duration::from_secs(5);
/// Confirmed seqs are remembered this long (for a resend after a lost reply).
const STORED_TTL: Duration = Duration::from_secs(600);

#[derive(Debug)]
pub enum SyncError {
    Unauthorized,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct GatewayStatus {
    pub id: u16,
    pub version: String,
    pub last_sync_secs_ago: u64,
    pub battery_pct: Option<u8>,
    /// Punches it holds that the server hasn't confirmed yet.
    pub queued: usize,
    /// It reaches this server through the relay, not directly.
    pub via_relay: bool,
}

enum PunchState {
    /// In the daemon's inbound queue (`taken` None) or taken by it at that
    /// time; stored once its PACK comes back.
    InFlight { at: Instant, taken: Option<Instant>, origin: u16, card: u32, bytes: Vec<u8> },
    Stored { at: Instant, bytes: Vec<u8> },
}

impl PunchState {
    fn bytes(&self) -> &[u8] {
        match self {
            PunchState::InFlight { bytes, .. } | PunchState::Stored { bytes, .. } => bytes,
        }
    }
}

struct GatewayInfo {
    version: String,
    battery_pct: Option<u8>,
    queued: usize,
    last_sync: Instant,
    via_relay: bool,
}

#[derive(Default)]
struct Inner {
    /// What the daemon reads next; a relayed punch carries its (gateway, seq).
    inbound: VecDeque<(ReceivedPacket, Option<(u16, u64)>)>,
    punches: HashMap<(u16, u64), PunchState>,
    commands: VecDeque<(Instant, OutCommand)>,
    next_command: u64,
    /// Identifies this server start: command ids count from 1 again after a
    /// restart, so a gateway that sees a new epoch forgets the old ids.
    epoch: u64,
    for_gateway: HashMap<u16, Vec<GatewayCommand>>,
    gateways: BTreeMap<u16, GatewayInfo>,
}

pub struct GatewayHub {
    key: String,
    retry: Duration,
    inner: Mutex<Inner>,
    stored: Condvar,
}

fn packet(src: u16, rssi: Option<i16>, bytes: &[u8]) -> Option<ReceivedPacket> {
    let mut payload = heapless::Vec::new();
    payload.extend_from_slice(bytes).ok()?;
    Some(ReceivedPacket { src_addr: src, rssi, payload })
}

/// (origin, card) of a PUNCH frame.
fn punch_key(bytes: &[u8]) -> Option<(u16, u32)> {
    (bytes.first() == Some(&0x01) && bytes.len() >= 10)
        .then(|| (u16::from_be_bytes([bytes[1], bytes[2]]), u32::from_be_bytes([bytes[5], bytes[6], bytes[7], bytes[8]])))
}

impl GatewayHub {
    pub fn new(key: String) -> Arc<Self> {
        Self::with_retry(key, RETRY)
    }

    pub fn with_retry(key: String, retry: Duration) -> Arc<Self> {
        let epoch = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64).max(1);
        Arc::new(Self { key, retry, inner: Mutex::new(Inner { next_command: 1, epoch, ..Default::default() }), stored: Condvar::new() })
    }

    pub fn epoch(&self) -> u64 {
        self.inner.lock().unwrap().epoch
    }

    /// One `POST /gateway/sync`.
    pub fn sync(&self, key: &str, req: SyncRequest) -> Result<SyncReply, SyncError> {
        if self.key.is_empty() || key != self.key {
            return Err(SyncError::Unauthorized);
        }
        Ok(self.sync_trusted(req, true, false))
    }

    /// A sync that is already authenticated: a gateway's own (`sync`), or one
    /// the relay carried (`fresh` = the gateway really synced since the last
    /// pull; when false only its leftover punches/frames are handled and its
    /// last-sync time is not refreshed, so a silent gateway keeps ageing).
    pub fn sync_trusted(&self, req: SyncRequest, fresh: bool, via_relay: bool) -> SyncReply {
        let gw = req.gateway;
        let mut inner = self.inner.lock().unwrap();
        let now = Instant::now();
        if fresh {
            inner.gateways.insert(gw, GatewayInfo {
                version: req.version.clone(),
                battery_pct: req.battery_pct,
                queued: req.punches.len(),
                last_sync: now,
                via_relay,
            });
        } else if !inner.gateways.contains_key(&gw) {
            // Known (its punches are ours) but not connected: no live sync seen.
            inner.gateways.insert(gw, GatewayInfo {
                version: req.version.clone(),
                battery_pct: req.battery_pct,
                queued: req.punches.len(),
                last_sync: now.checked_sub(Duration::from_secs(3600)).unwrap_or(now),
                via_relay,
            });
        }
        for f in &req.frames {
            let Some(bytes) = from_hex(&f.hex) else { continue };
            // A punch addressed to another gateway was overheard: that
            // gateway acks it and brings it, so it would be stored twice.
            if bytes.first() == Some(&0x01) && bytes.len() >= 5 {
                let dest = u16::from_be_bytes([bytes[3], bytes[4]]);
                if inner.gateways.contains_key(&dest) {
                    continue;
                }
            }
            if let Some(p) = packet(f.src, f.rssi, &bytes) {
                inner.inbound.push_back((p, None));
            }
        }
        let mut waiting = Vec::new();
        for p in &req.punches {
            // Unreadable (not a whole PUNCH frame): confirmed, so the gateway
            // drops it instead of offering it forever.
            let readable = from_hex(&p.hex).filter(|b| crate::sportident::CardReadout::parse_payload(b).is_some());
            let Some((bytes, (origin, card))) = readable.and_then(|b| punch_key(&b).map(|k| (b, k))) else {
                log::warn!("gateway {gw}: unreadable punch #{} dropped: {}", p.seq, p.hex);
                inner.punches.insert((gw, p.seq), PunchState::Stored { at: now, bytes: Vec::new() });
                continue;
            };
            let offer = match inner.punches.get(&(gw, p.seq)) {
                // The same seq with another punch: the gateway's queue
                // started over, or two gateways share an address. A new punch.
                Some(state) if state.bytes() != bytes.as_slice() => {
                    log::warn!("gateway {gw}: punch #{} isn't the one it had before: two gateways with the same number, or its queue was reset", p.seq);
                    true
                }
                Some(PunchState::Stored { .. }) => false,
                // Still waiting in line, or taken but not stored yet.
                Some(PunchState::InFlight { taken, .. }) => taken.is_some_and(|t| t.elapsed() >= self.retry),
                None => true,
            };
            if offer {
                if let Some(pkt) = packet(p.src, p.rssi, &bytes) {
                    inner.inbound.push_back((pkt, Some((gw, p.seq))));
                    inner.punches.insert((gw, p.seq), PunchState::InFlight { at: now, taken: None, origin, card, bytes });
                }
            }
            if matches!(inner.punches.get(&(gw, p.seq)), Some(PunchState::InFlight { .. })) {
                waiting.push(p.seq);
            }
        }
        // Give the daemon a moment to store them, so this reply confirms them.
        let deadline = now + STORE_WAIT;
        while waiting.iter().any(|s| matches!(inner.punches.get(&(gw, *s)), Some(PunchState::InFlight { .. }))) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            inner = self.stored.wait_timeout(inner, left).unwrap().0;
        }
        let stored = req
            .punches
            .iter()
            .filter(|p| matches!(inner.punches.get(&(gw, p.seq)), Some(PunchState::Stored { .. })))
            .map(|p| p.seq)
            .collect();
        inner.punches.retain(|_, s| match s {
            PunchState::Stored { at, .. } => at.elapsed() < STORED_TTL,
            PunchState::InFlight { at, .. } => at.elapsed() < STORED_TTL,
        });
        inner.commands.retain(|(at, _)| at.elapsed() < COMMAND_TTL);
        let epoch = inner.epoch;
        let latest_command = inner.next_command - 1;
        let commands = match req.epoch {
            Some(e) if e == epoch => inner.commands.iter().filter(|(_, c)| c.id > req.last_command).map(|(_, c)| c.clone()).collect(),
            // Its ids are from an earlier server start: everything current is new to it.
            Some(_) => inner.commands.iter().map(|(_, c)| c.clone()).collect(),
            // A gateway that just started: it begins after `latest_command`,
            // rather than repeating the last minute's commands.
            None => Vec::new(),
        };
        let gateway = inner.for_gateway.remove(&gw).unwrap_or_default();
        let local = chrono::Local::now();
        SyncReply {
            stored,
            commands,
            gateway,
            unix_ms: local.timestamp_millis(),
            utc_offset_s: local.offset().local_minus_utc(),
            epoch,
            latest_command,
        }
    }

    /// Something for one gateway itself (update, reboot, TX power).
    pub fn gateway_command(&self, gateway: u16, cmd: GatewayCommand) {
        self.inner.lock().unwrap().for_gateway.entry(gateway).or_default().push(cmd);
    }

    pub fn status(&self) -> Vec<GatewayStatus> {
        self.inner
            .lock()
            .unwrap()
            .gateways
            .iter()
            .map(|(id, g)| GatewayStatus {
                id: *id,
                version: g.version.clone(),
                last_sync_secs_ago: g.last_sync.elapsed().as_secs(),
                battery_pct: g.battery_pct,
                queued: g.queued,
                via_relay: g.via_relay,
            })
            .collect()
    }

    /// Any gateway synced in the last 30 s (the page's "Radio" fact).
    pub fn any_connected(&self) -> bool {
        self.inner.lock().unwrap().gateways.values().any(|g| g.last_sync.elapsed() < CONNECTED)
    }

    fn connected_ids(inner: &Inner) -> Vec<u16> {
        inner.gateways.iter().filter(|(_, g)| g.last_sync.elapsed() < CONNECTED).map(|(id, _)| *id).collect()
    }
}

/// The daemon's radio: what the gateways relayed comes in, commands go out
/// through them.
pub struct GatewayRadio(Arc<GatewayHub>);

impl GatewayRadio {
    pub fn new(hub: Arc<GatewayHub>) -> Self {
        Self(hub)
    }
}

impl crate::backend::Radio for GatewayRadio {
    fn send(&mut self, dest: u16, payload: &[u8]) -> Result<()> {
        let mut inner = self.0.inner.lock().unwrap();
        if payload.first() == Some(&0x02) && payload.len() >= 7 {
            // The daemon stored a relayed punch: confirm it to its gateway.
            let origin = u16::from_be_bytes([payload[1], payload[2]]);
            let card = u32::from_be_bytes([payload[3], payload[4], payload[5], payload[6]]);
            for s in inner.punches.values_mut() {
                if let PunchState::InFlight { origin: o, card: c, bytes, .. } = s {
                    if *o == origin && *c == card {
                        *s = PunchState::Stored { at: Instant::now(), bytes: std::mem::take(bytes) };
                    }
                }
            }
            self.0.stored.notify_all();
            return Ok(());
        }
        if payload.starts_with(b"CACK ") {
            return Ok(());
        }
        let id = inner.next_command;
        inner.next_command += 1;
        inner.commands.push_back((Instant::now(), OutCommand { id, dest, hex: to_hex(payload) }));
        Ok(())
    }

    fn receive(&mut self) -> Result<Option<ReceivedPacket>> {
        let mut inner = self.0.inner.lock().unwrap();
        let Some((packet, key)) = inner.inbound.pop_front() else { return Ok(None) };
        if let Some(PunchState::InFlight { taken, .. }) = key.and_then(|k| inner.punches.get_mut(&k)) {
            *taken = Some(Instant::now());
        }
        Ok(Some(packet))
    }

    fn set_tx_power(&mut self, dbm: i8) -> Result<()> {
        let mut inner = self.0.inner.lock().unwrap();
        for id in GatewayHub::connected_ids(&inner) {
            inner.for_gateway.entry(id).or_default().push(GatewayCommand::TxPower { dbm });
        }
        Ok(())
    }

    fn accepts_punches_for(&self, dest: u16) -> bool {
        self.0.inner.lock().unwrap().gateways.contains_key(&dest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Radio;
    use loc_gateway_core::sync::{to_hex, GatewayCommand, QueuedPunch, RelayedFrame, SyncRequest};

    const PUNCH: [u8; 15] = [1, 0, 10, 0, 1, 0, 0, 4, 210, 1, 31, 0, 0, 0x8c, 0xa0];

    fn req(punches: Vec<QueuedPunch>, frames: Vec<RelayedFrame>, last_command: u64) -> SyncRequest {
        SyncRequest { gateway: 1, version: "0.6.0".into(), battery_pct: Some(90), punches, frames, last_command, epoch: None }
    }

    fn punch(seq: u64) -> QueuedPunch {
        QueuedPunch { seq, src: 10, rssi: Some(-97), age_ms: 10, hex: to_hex(&PUNCH) }
    }

    /// Plays the daemon: takes what the gateway relayed and acks punches.
    fn daemon_acks(radio: &mut GatewayRadio) -> Vec<(u16, Vec<u8>)> {
        let mut got = Vec::new();
        while let Some(p) = radio.receive().unwrap() {
            if p.payload.first() == Some(&1) {
                radio.send(p.src_addr, &crate::protocol::encode_punch_ack(10, 1234)).unwrap();
            }
            got.push((p.src_addr, p.payload.to_vec()));
        }
        got
    }

    #[test]
    fn sync_requires_key() {
        let hub = GatewayHub::new("secret".into());
        assert!(matches!(hub.sync("wrong", req(vec![punch(1)], vec![], 0)), Err(SyncError::Unauthorized)));
        assert!(hub.status().is_empty());
        let mut radio = GatewayRadio::new(Arc::clone(&hub));
        assert!(radio.receive().unwrap().is_none(), "nothing relayed");
    }

    #[test]
    fn relayed_punch_confirmed_once_stored_and_ack_not_sent() {
        let hub = GatewayHub::new("k".into());
        let mut radio = GatewayRadio::new(Arc::clone(&hub));
        let h = Arc::clone(&hub);
        let t = std::thread::spawn(move || h.sync("k", req(vec![punch(7)], vec![], 0)).ok().unwrap());
        std::thread::sleep(std::time::Duration::from_millis(50));
        let got = daemon_acks(&mut radio);
        assert_eq!(got, vec![(10, PUNCH.to_vec())]);
        let reply = t.join().unwrap();
        assert_eq!(reply.stored, vec![7]);
        assert!(reply.commands.is_empty(), "the PACK isn't transmitted");
        assert!(radio.accepts_punches_for(1), "punches for the gateway's address are ours");
    }

    #[test]
    fn resent_seq_stored_once() {
        let hub = GatewayHub::new("k".into());
        let mut radio = GatewayRadio::new(Arc::clone(&hub));
        let h = Arc::clone(&hub);
        let t = std::thread::spawn(move || h.sync("k", req(vec![punch(7)], vec![], 0)).ok().unwrap());
        std::thread::sleep(std::time::Duration::from_millis(50));
        daemon_acks(&mut radio);
        t.join().unwrap();
        // The reply got lost: the gateway sends seq 7 again.
        let again = hub.sync("k", req(vec![punch(7)], vec![], 0)).ok().unwrap();
        assert_eq!(again.stored, vec![7]);
        assert!(radio.receive().unwrap().is_none(), "not handed to the daemon twice");
    }

    #[test]
    fn unstored_punch_is_offered_again_later() {
        let hub = GatewayHub::with_retry(String::from("k"), std::time::Duration::from_millis(100));
        let mut radio = GatewayRadio::new(Arc::clone(&hub));
        let r = hub.sync("k", req(vec![punch(7)], vec![], 0)).ok().unwrap();
        assert!(r.stored.is_empty(), "the daemon never stored it (store error)");
        assert!(radio.receive().unwrap().is_some());
        std::thread::sleep(std::time::Duration::from_millis(150));
        hub.sync("k", req(vec![punch(7)], vec![], 0)).ok().unwrap();
        assert!(radio.receive().unwrap().is_some(), "handed to the daemon again");
    }

    #[test]
    fn unreadable_punch_is_confirmed_and_dropped() {
        // A PUNCH tag but the wrong length: the daemon could never store it,
        // so the gateway would offer it forever and lose a queue slot.
        let hub = GatewayHub::new("k".into());
        let mut radio = GatewayRadio::new(Arc::clone(&hub));
        let bad = QueuedPunch { seq: 9, src: 10, rssi: None, age_ms: 0, hex: "01000a00010000000004d2011f00008ca0".into() };
        let r = hub.sync("k", req(vec![bad], vec![], 0)).ok().unwrap();
        assert_eq!(r.stored, vec![9]);
        assert!(radio.receive().unwrap().is_none(), "not handed to the daemon");
    }

    #[test]
    fn backlog_is_not_offered_twice() {
        // 60 punches wait in the inbound queue longer than the retry time:
        // they must not be handed to the daemon a second time (stored twice).
        let hub = GatewayHub::with_retry(String::from("k"), std::time::Duration::from_millis(50));
        let mut radio = GatewayRadio::new(Arc::clone(&hub));
        let punches: Vec<QueuedPunch> = (1..=60).map(punch).collect();
        hub.sync("k", req(punches.clone(), vec![], 0)).ok().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        hub.sync("k", req(punches, vec![], 0)).ok().unwrap();
        let mut n = 0;
        while radio.receive().unwrap().is_some() {
            n += 1;
        }
        assert_eq!(n, 60, "each queued punch handed over once");
    }

    #[test]
    fn punch_for_another_gateway_is_not_relayed() {
        let hub = GatewayHub::new("k".into());
        let mut radio = GatewayRadio::new(Arc::clone(&hub));
        let mut other = req(vec![], vec![], 0);
        other.gateway = 2;
        hub.sync("k", other).ok().unwrap();
        // Gateway 1 overhears a punch addressed to gateway 2: gateway 2 brings it.
        let mut for_two = PUNCH;
        for_two[4] = 2;
        hub.sync("k", req(vec![], vec![RelayedFrame { src: 10, rssi: None, age_ms: 0, hex: to_hex(&for_two) }], 0)).ok().unwrap();
        assert!(radio.receive().unwrap().is_none());
    }

    #[test]
    fn reused_seq_with_another_punch_is_not_confirmed_unstored() {
        let hub = GatewayHub::new("k".into());
        let mut radio = GatewayRadio::new(Arc::clone(&hub));
        let h = Arc::clone(&hub);
        let t = std::thread::spawn(move || h.sync("k", req(vec![punch(7)], vec![], 0)).ok().unwrap());
        std::thread::sleep(std::time::Duration::from_millis(50));
        daemon_acks(&mut radio);
        t.join().unwrap();
        // Seq 7 again, but a different punch (a reset queue, a second gateway
        // on the same address): it must reach the daemon, not be confirmed.
        let mut other = PUNCH;
        other[8] = 211; // card 1235
        let p = QueuedPunch { seq: 7, src: 10, rssi: None, age_ms: 0, hex: to_hex(&other) };
        let r = hub.sync("k", req(vec![p], vec![], 0)).ok().unwrap();
        assert!(r.stored.is_empty());
        assert_eq!(radio.receive().unwrap().unwrap().payload.to_vec(), other.to_vec());
    }

    #[test]
    fn commands_survive_a_server_restart() {
        // A gateway that saw command 500 from a previous server instance.
        let hub = GatewayHub::new("k".into());
        let mut radio = GatewayRadio::new(Arc::clone(&hub));
        let mut r0 = req(vec![], vec![], 500);
        r0.epoch = Some(1);
        let first = hub.sync("k", r0).ok().unwrap();
        assert_ne!(first.epoch, 1);
        radio.send(10, b"CFGQUERY 10").unwrap();
        let mut r1 = req(vec![], vec![], 500);
        r1.epoch = Some(1);
        let reply = hub.sync("k", r1).ok().unwrap();
        assert_eq!(reply.commands.len(), 1, "a new server's commands reach a gateway that saw higher ids");
    }

    #[test]
    fn a_fresh_gateway_doesnt_replay_old_commands() {
        let hub = GatewayHub::new("k".into());
        let mut radio = GatewayRadio::new(Arc::clone(&hub));
        hub.sync("k", req(vec![], vec![], 0)).ok().unwrap();
        radio.send(10, b"siclock").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        let hub_epoch = hub.sync("k", req(vec![], vec![], 1)).ok().unwrap().epoch;
        // The gateway restarts (last_command 0, no epoch) 10 s later: the
        // command from before isn't sent again.
        let mut fresh = req(vec![], vec![], 0);
        fresh.epoch = None;
        let r = hub.sync("k", fresh).ok().unwrap();
        assert!(r.commands.is_empty());
        assert_eq!(r.epoch, hub_epoch);
        assert_eq!(r.latest_command, 1, "where it starts from");
    }

    #[test]
    fn frames_relayed_with_rssi() {
        let hub = GatewayHub::new("k".into());
        let mut radio = GatewayRadio::new(Arc::clone(&hub));
        hub.sync("k", req(vec![], vec![RelayedFrame { src: 11, rssi: Some(-80), age_ms: 3, hex: "03".into() }], 0)).ok().unwrap();
        let p = radio.receive().unwrap().unwrap();
        assert_eq!((p.src_addr, p.rssi, p.payload.as_slice()), (11, Some(-80), &[3u8][..]));
    }

    #[test]
    fn sync_trusted_skips_the_key_and_marks_via_relay() {
        let hub = GatewayHub::new("secret".into());
        let reply = hub.sync_trusted(req(vec![], vec![], 0), true, true);
        assert_eq!(reply.stored, Vec::<u64>::new());
        let s = &hub.status()[0];
        assert!(s.via_relay && s.last_sync_secs_ago < 2);
        hub.sync("secret", req(vec![], vec![], 0)).ok().unwrap();
        assert!(!hub.status()[0].via_relay, "a direct sync clears it");
    }

    #[test]
    fn a_stale_relayed_entry_does_not_refresh_last_sync() {
        let hub = GatewayHub::new("k".into());
        hub.sync_trusted(req(vec![], vec![], 0), true, true);
        hub.inner.lock().unwrap().gateways.get_mut(&1).unwrap().last_sync = Instant::now() - Duration::from_secs(100);
        hub.sync_trusted(req(vec![], vec![], 0), false, true);
        assert!(hub.status()[0].last_sync_secs_ago >= 100, "not fresh: the gateway is still silent");
        hub.sync_trusted(req(vec![], vec![], 0), true, true);
        assert!(hub.status()[0].last_sync_secs_ago < 2);
    }

    #[test]
    fn an_unknown_relayed_gateway_is_known_but_not_connected() {
        let hub = GatewayHub::new("k".into());
        let radio = GatewayRadio::new(Arc::clone(&hub));
        hub.sync_trusted(req(vec![], vec![], 0), false, true);
        assert!(radio.accepts_punches_for(1), "its punches are ours (after a local server restart)");
        assert!(!hub.any_connected());
        assert!(hub.status()[0].last_sync_secs_ago >= 3600);
    }

    #[test]
    fn commands_go_to_gateways_once() {
        let hub = GatewayHub::new("k".into());
        let mut radio = GatewayRadio::new(Arc::clone(&hub));
        hub.sync("k", req(vec![], vec![], 0)).ok().unwrap();
        radio.send(10, b"CFGQUERY 10").unwrap();
        radio.send(10, b"CACK 10").unwrap();
        let mut current = req(vec![], vec![], 0);
        current.epoch = Some(hub.epoch());
        let r = hub.sync("k", current).ok().unwrap();
        assert_eq!(r.commands.len(), 1, "CACK isn't transmitted: {:?}", r.commands);
        assert_eq!((r.commands[0].dest, r.commands[0].hex.as_str()), (10, to_hex(b"CFGQUERY 10").as_str()));
        let id = r.commands[0].id;
        let mut after = req(vec![], vec![], id);
        after.epoch = Some(hub.epoch());
        let r = hub.sync("k", after).ok().unwrap();
        assert!(r.commands.is_empty(), "already transmitted");
    }

    #[test]
    fn gateway_commands_and_power() {
        let hub = GatewayHub::new("k".into());
        let mut radio = GatewayRadio::new(Arc::clone(&hub));
        hub.sync("k", req(vec![], vec![], 0)).ok().unwrap();
        hub.gateway_command(1, GatewayCommand::Update { force: false });
        radio.set_tx_power(14).unwrap();
        let r = hub.sync("k", req(vec![], vec![], 0)).ok().unwrap();
        assert_eq!(r.gateway, vec![GatewayCommand::Update { force: false }, GatewayCommand::TxPower { dbm: 14 }]);
        assert!(hub.sync("k", req(vec![], vec![], 0)).ok().unwrap().gateway.is_empty(), "handed out once");
        let s = &hub.status()[0];
        assert_eq!((s.id, s.battery_pct, s.version.as_str()), (1, Some(90), "0.6.0"));
        assert!(hub.any_connected());
    }
}
