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
}

enum PunchState {
    /// Handed to the daemon at this time; stored once its PACK comes back.
    InFlight { at: Instant, origin: u16, card: u32 },
    Stored { at: Instant },
}

struct GatewayInfo {
    version: String,
    battery_pct: Option<u8>,
    queued: usize,
    last_sync: Instant,
}

#[derive(Default)]
struct Inner {
    inbound: VecDeque<ReceivedPacket>,
    punches: HashMap<(u16, u64), PunchState>,
    commands: VecDeque<(Instant, OutCommand)>,
    next_command: u64,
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
        Arc::new(Self { key, retry, inner: Mutex::new(Inner { next_command: 1, ..Default::default() }), stored: Condvar::new() })
    }

    /// One `POST /gateway/sync`.
    pub fn sync(&self, key: &str, req: SyncRequest) -> Result<SyncReply, SyncError> {
        if self.key.is_empty() || key != self.key {
            return Err(SyncError::Unauthorized);
        }
        let gw = req.gateway;
        let mut inner = self.inner.lock().unwrap();
        let now = Instant::now();
        inner.gateways.insert(gw, GatewayInfo {
            version: req.version.clone(),
            battery_pct: req.battery_pct,
            queued: req.punches.len(),
            last_sync: now,
        });
        for f in &req.frames {
            if let Some(p) = from_hex(&f.hex).and_then(|b| packet(f.src, f.rssi, &b)) {
                inner.inbound.push_back(p);
            }
        }
        let mut waiting = Vec::new();
        for p in &req.punches {
            // Unreadable (not a whole PUNCH frame): confirmed, so the gateway
            // drops it instead of offering it forever.
            let readable = from_hex(&p.hex).filter(|b| crate::sportident::CardReadout::parse_payload(b).is_some());
            let Some((bytes, (origin, card))) = readable.and_then(|b| punch_key(&b).map(|k| (b, k))) else {
                log::warn!("gateway {gw}: unreadable punch #{} dropped: {}", p.seq, p.hex);
                inner.punches.insert((gw, p.seq), PunchState::Stored { at: now });
                continue;
            };
            let offer = match inner.punches.get(&(gw, p.seq)) {
                Some(PunchState::Stored { .. }) => false,
                Some(PunchState::InFlight { at, .. }) => at.elapsed() >= self.retry,
                None => true,
            };
            if offer {
                if let Some(pkt) = packet(p.src, p.rssi, &bytes) {
                    inner.inbound.push_back(pkt);
                    inner.punches.insert((gw, p.seq), PunchState::InFlight { at: now, origin, card });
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
            PunchState::Stored { at } => at.elapsed() < STORED_TTL,
            PunchState::InFlight { at, .. } => at.elapsed() < STORED_TTL,
        });
        inner.commands.retain(|(at, _)| at.elapsed() < COMMAND_TTL);
        let commands = inner.commands.iter().filter(|(_, c)| c.id > req.last_command).map(|(_, c)| c.clone()).collect();
        let gateway = inner.for_gateway.remove(&gw).unwrap_or_default();
        let local = chrono::Local::now();
        Ok(SyncReply {
            stored,
            commands,
            gateway,
            unix_ms: local.timestamp_millis(),
            utc_offset_s: local.offset().local_minus_utc(),
        })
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
                if matches!(s, PunchState::InFlight { origin: o, card: c, .. } if *o == origin && *c == card) {
                    *s = PunchState::Stored { at: Instant::now() };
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
        Ok(self.0.inner.lock().unwrap().inbound.pop_front())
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
        SyncRequest { gateway: 1, version: "0.6.0".into(), battery_pct: Some(90), punches, frames, last_command }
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
    fn frames_relayed_with_rssi() {
        let hub = GatewayHub::new("k".into());
        let mut radio = GatewayRadio::new(Arc::clone(&hub));
        hub.sync("k", req(vec![], vec![RelayedFrame { src: 11, rssi: Some(-80), age_ms: 3, hex: "03".into() }], 0)).ok().unwrap();
        let p = radio.receive().unwrap().unwrap();
        assert_eq!((p.src_addr, p.rssi, p.payload.as_slice()), (11, Some(-80), &[3u8][..]));
    }

    #[test]
    fn commands_go_to_gateways_once() {
        let hub = GatewayHub::new("k".into());
        let mut radio = GatewayRadio::new(Arc::clone(&hub));
        hub.sync("k", req(vec![], vec![], 0)).ok().unwrap();
        radio.send(10, b"CFGQUERY 10").unwrap();
        radio.send(10, b"CACK 10").unwrap();
        let r = hub.sync("k", req(vec![], vec![], 0)).ok().unwrap();
        assert_eq!(r.commands.len(), 1, "CACK isn't transmitted: {:?}", r.commands);
        assert_eq!((r.commands[0].dest, r.commands[0].hex.as_str()), (10, to_hex(b"CFGQUERY 10").as_str()));
        let id = r.commands[0].id;
        let r = hub.sync("k", req(vec![], vec![], id)).ok().unwrap();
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
