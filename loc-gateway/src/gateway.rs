//! The gateway's loop, one `tick` at a time — hardware-free, so the tests
//! drive it with a fake radio, server and clock.

use loc_gateway_core::frames::{beacon, classify, config_ack, punch_ack, FrameBuffer, Incoming};
use loc_gateway_core::queue::{PunchQueue, Push, QueueStore};
use loc_gateway_core::sync::{from_hex, GatewayCommand, RelayedFrame, SyncReply, SyncRequest};

/// A frame heard: (sender, RSSI, payload).
pub type Heard = (u16, Option<i16>, Vec<u8>);

/// The gateway's radio.
pub trait GwRadio {
    fn send(&mut self, dest: u16, payload: &[u8]) -> Result<(), String>;
    /// (sender, RSSI, payload) of the next frame heard, if any.
    fn receive(&mut self) -> Result<Option<Heard>, String>;
    fn set_tx_power(&mut self, dbm: i8) -> Result<(), String>;
    /// Checks the radio still has its settings and re-initializes it if
    /// not (it can lose them); Some(what was wrong) when it did.
    fn check_and_recover(&mut self) -> Result<Option<String>, String> {
        Ok(None)
    }
}

/// `POST /gateway/sync` to the server.
pub trait SyncClient {
    fn sync(&mut self, req: &SyncRequest) -> Result<SyncReply, String>;
}

pub struct GatewayConfig {
    /// This gateway's LoRa address (what its nodes send to).
    pub addr: u16,
    pub beacon_interval_ms: u64,
    pub version: String,
}

/// What the caller must do after a tick.
#[derive(Debug, Default)]
pub struct TickOutcome {
    /// The server asked for a restart (the container restarts the program).
    pub reboot: bool,
}

const SYNC_INTERVAL_MS: u64 = 1_000;
/// Punches per sync (the rest go in the next ones).
const PUNCHES_PER_SYNC: usize = 50;
/// Frames waiting for the server: live data, so bounded (200 or 10 min).
const MAX_FRAMES: usize = 200;
const MAX_FRAME_AGE_MS: u64 = 600_000;

pub struct Gateway<S: QueueStore> {
    cfg: GatewayConfig,
    queue: PunchQueue<S>,
    frames: FrameBuffer,
    /// Drained from `frames` but not yet accepted by the server.
    unsent: Vec<RelayedFrame>,
    last_command: u64,
    last_sync_ms: Option<u64>,
    last_beacon_ms: Option<u64>,
    /// The server's UTC offset (the beacon's time zone), once synced.
    utc_offset_s: Option<i32>,
}

impl<S: QueueStore> Gateway<S> {
    pub fn new(cfg: GatewayConfig, store: S, capacity: usize) -> Self {
        Self {
            cfg,
            queue: PunchQueue::new(store, capacity),
            frames: FrameBuffer::new(MAX_FRAMES, MAX_FRAME_AGE_MS),
            unsent: Vec::new(),
            last_command: 0,
            last_sync_ms: None,
            last_beacon_ms: None,
            utc_offset_s: None,
        }
    }

    /// Handles what the radio heard, syncs once a second, transmits the
    /// server's commands and sends the beacon. `now_ms` is monotonic,
    /// `unix_ms` the wall clock (NTP on the Pi).
    pub fn tick(&mut self, now_ms: u64, unix_ms: i64, radio: &mut dyn GwRadio, client: &mut dyn SyncClient) -> TickOutcome {
        let mut out = TickOutcome::default();
        loop {
            match radio.receive() {
                Ok(Some((src, rssi, payload))) => self.heard(src, rssi, &payload, now_ms, radio),
                Ok(None) => break,
                Err(e) => {
                    log::warn!("radio receive failed: {e}");
                    break;
                }
            }
        }
        if self.last_sync_ms.is_none_or(|t| now_ms.saturating_sub(t) >= SYNC_INTERVAL_MS) {
            self.last_sync_ms = Some(now_ms);
            if let Some(reply) = self.sync(now_ms, client) {
                self.utc_offset_s = Some(reply.utc_offset_s);
                for c in reply.commands {
                    if c.id <= self.last_command {
                        continue;
                    }
                    if let Some(bytes) = from_hex(&c.hex) {
                        if let Err(e) = radio.send(c.dest, &bytes) {
                            log::warn!("command {} to {} not sent: {e}", c.id, c.dest);
                        }
                    }
                    self.last_command = c.id;
                }
                for g in reply.gateway {
                    match g {
                        GatewayCommand::TxPower { dbm } => {
                            if let Err(e) = radio.set_tx_power(dbm) {
                                log::warn!("TX power {dbm} dBm not applied: {e}");
                            }
                        }
                        GatewayCommand::Reboot => out.reboot = true,
                        GatewayCommand::Update { .. } => {
                            log::warn!("update requested: the Pi gateway is updated with scripts/deploy.py");
                        }
                    }
                }
            }
        }
        if let Some(offset) = self.utc_offset_s {
            if self.cfg.beacon_interval_ms > 0
                && self.last_beacon_ms.is_none_or(|t| now_ms.saturating_sub(t) >= self.cfg.beacon_interval_ms)
            {
                self.last_beacon_ms = Some(now_ms);
                let b = beacon((unix_ms / 1000).clamp(0, u32::MAX as i64) as u32, (offset / 900) as i8);
                if let Err(e) = radio.send(0xFFFF, &b) {
                    log::warn!("beacon not sent: {e}");
                }
            }
        }
        out
    }

    fn heard(&mut self, src: u16, rssi: Option<i16>, payload: &[u8], now_ms: u64, radio: &mut dyn GwRadio) {
        match classify(payload) {
            Incoming::Punch { origin, dest } if dest == self.cfg.addr => {
                match self.queue.push(src, rssi, payload, now_ms) {
                    Push::Queued(_) | Push::Duplicate => {
                        if let Some(ack) = punch_ack(payload) {
                            if let Err(e) = radio.send(src, &ack) {
                                log::warn!("ack to {src} not sent: {e}");
                            }
                        }
                    }
                    Push::Full => log::warn!("punch queue full: punch from {origin} not acked (the node keeps it)"),
                    Push::StoreError => log::error!("punch from {origin} couldn't be saved: not acked"),
                }
            }
            Incoming::Version { origin } => {
                if let Err(e) = radio.send(src, config_ack(origin).as_bytes()) {
                    log::warn!("CACK to {src} not sent: {e}");
                }
                self.frames.push(src, rssi, payload, now_ms);
            }
            _ => self.frames.push(src, rssi, payload, now_ms),
        }
    }

    fn sync(&mut self, now_ms: u64, client: &mut dyn SyncClient) -> Option<SyncReply> {
        self.unsent.extend(self.frames.drain(now_ms));
        let excess = self.unsent.len().saturating_sub(MAX_FRAMES);
        self.unsent.drain(..excess);
        let req = SyncRequest {
            gateway: self.cfg.addr,
            version: self.cfg.version.clone(),
            battery_pct: None,
            punches: self.queue.pending(PUNCHES_PER_SYNC, now_ms),
            frames: self.unsent.clone(),
            last_command: self.last_command,
        };
        match client.sync(&req) {
            Ok(reply) => {
                self.unsent.clear();
                self.queue.confirm(&reply.stored);
                Some(reply)
            }
            Err(e) => {
                log::warn!("sync failed: {e} ({} punch(es) waiting)", self.queue.len());
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loc_gateway_core::queue::MemStore;
    use loc_gateway_core::sync::{to_hex, GatewayCommand, OutCommand, SyncReply, SyncRequest};
    use std::collections::VecDeque;

    const PUNCH: [u8; 15] = [1, 0, 10, 0, 1, 0, 0, 4, 210, 1, 31, 0, 0, 0x8c, 0xa0];
    const PACK: [u8; 7] = [2, 0, 10, 0, 0, 4, 210];

    #[derive(Default)]
    struct FakeRadio {
        inbox: VecDeque<Heard>,
        sent: Vec<(u16, Vec<u8>)>,
        power: Option<i8>,
    }
    impl GwRadio for FakeRadio {
        fn send(&mut self, dest: u16, payload: &[u8]) -> Result<(), String> {
            self.sent.push((dest, payload.to_vec()));
            Ok(())
        }
        fn receive(&mut self) -> Result<Option<Heard>, String> {
            Ok(self.inbox.pop_front())
        }
        fn set_tx_power(&mut self, dbm: i8) -> Result<(), String> {
            self.power = Some(dbm);
            Ok(())
        }
    }

    /// A server that stores every punch it's sent, or is down.
    #[derive(Default)]
    struct FakeServer {
        down: bool,
        requests: Vec<SyncRequest>,
        commands: Vec<OutCommand>,
        gateway: Vec<GatewayCommand>,
    }
    impl SyncClient for FakeServer {
        fn sync(&mut self, req: &SyncRequest) -> Result<SyncReply, String> {
            self.requests.push(req.clone());
            if self.down {
                return Err("connection refused".into());
            }
            Ok(SyncReply {
                stored: req.punches.iter().map(|p| p.seq).collect(),
                commands: self.commands.iter().filter(|c| c.id > req.last_command).cloned().collect(),
                gateway: std::mem::take(&mut self.gateway),
                unix_ms: 1_765_219_445_000,
                utc_offset_s: 3600,
            })
        }
    }

    /// What was sent, beacons left out.
    fn sent(radio: &FakeRadio) -> Vec<(u16, Vec<u8>)> {
        radio.sent.iter().filter(|(d, _)| *d != 0xFFFF).cloned().collect()
    }

    fn gw(store: MemStore, capacity: usize) -> Gateway<MemStore> {
        Gateway::new(GatewayConfig { addr: 1, beacon_interval_ms: 60_000, version: "0.6.0".into() }, store, capacity)
    }

    #[test]
    fn punch_acked_after_queued() {
        let store = MemStore::default();
        let mut g = gw(store.clone(), 10);
        let (mut radio, mut server) = (FakeRadio::default(), FakeServer { down: true, ..Default::default() });
        radio.inbox.push_back((10, Some(-90), PUNCH.to_vec()));
        g.tick(0, 0, &mut radio, &mut server);
        assert_eq!(radio.sent, vec![(10, PACK.to_vec())]);
        assert_eq!(loc_gateway_core::queue::PunchQueue::new(store, 10).len(), 1, "saved before the ack");
    }

    #[test]
    fn full_queue_no_ack() {
        let mut g = gw(MemStore::default(), 0);
        let (mut radio, mut server) = (FakeRadio::default(), FakeServer { down: true, ..Default::default() });
        radio.inbox.push_back((10, None, PUNCH.to_vec()));
        g.tick(0, 0, &mut radio, &mut server);
        assert!(radio.sent.is_empty(), "no room: the node keeps it");
    }

    #[test]
    fn punch_for_another_address_is_relayed_not_acked() {
        let mut g = gw(MemStore::default(), 10);
        let (mut radio, mut server) = (FakeRadio::default(), FakeServer::default());
        let mut other = PUNCH;
        other[4] = 2; // dest 2
        radio.inbox.push_back((10, None, other.to_vec()));
        g.tick(0, 0, &mut radio, &mut server);
        assert!(sent(&radio).is_empty());
        assert_eq!(server.requests[0].frames[0].hex, to_hex(&other));
        assert!(server.requests[0].punches.is_empty());
    }

    #[test]
    fn version_gets_cack() {
        let mut g = gw(MemStore::default(), 10);
        let (mut radio, mut server) = (FakeRadio::default(), FakeServer::default());
        radio.inbox.push_back((10, None, b"VERSION 10 0.5.0".to_vec()));
        g.tick(0, 0, &mut radio, &mut server);
        assert_eq!(radio.sent[0], (10, b"CACK 10".to_vec()));
        assert_eq!(server.requests[0].frames[0].hex, to_hex(b"VERSION 10 0.5.0"), "also relayed");
    }

    #[test]
    fn confirmed_punches_deleted() {
        let store = MemStore::default();
        let mut g = gw(store.clone(), 10);
        let (mut radio, mut server) = (FakeRadio::default(), FakeServer::default());
        radio.inbox.push_back((10, None, PUNCH.to_vec()));
        g.tick(0, 0, &mut radio, &mut server);
        assert_eq!(server.requests[0].punches.len(), 1);
        assert_eq!(loc_gateway_core::queue::PunchQueue::new(store, 10).len(), 0);
    }

    #[test]
    fn server_down_punches_and_frames_kept() {
        let mut g = gw(MemStore::default(), 10);
        let (mut radio, mut server) = (FakeRadio::default(), FakeServer { down: true, ..Default::default() });
        radio.inbox.push_back((10, None, PUNCH.to_vec()));
        radio.inbox.push_back((11, None, vec![3, 0, 0, 0, 0]));
        for t in 0..5 {
            g.tick(t * 1000, 0, &mut radio, &mut server);
        }
        server.down = false;
        g.tick(5000, 0, &mut radio, &mut server);
        let last = server.requests.last().unwrap();
        assert_eq!(last.punches.len(), 1);
        assert_eq!(last.frames.len(), 1, "frames kept across failed syncs");
        assert_eq!(server.requests.len(), 6, "one sync a second");
    }

    #[test]
    fn commands_transmitted_in_order_once() {
        let mut g = gw(MemStore::default(), 10);
        let (mut radio, mut server) = (FakeRadio::default(), FakeServer::default());
        server.commands = vec![
            OutCommand { id: 1, dest: 10, hex: to_hex(b"CFGQUERY 10") },
            OutCommand { id: 2, dest: 11, hex: to_hex(b"CFGQUERY 11") },
        ];
        g.tick(0, 0, &mut radio, &mut server);
        g.tick(1000, 0, &mut radio, &mut server);
        assert_eq!(sent(&radio), vec![(10, b"CFGQUERY 10".to_vec()), (11, b"CFGQUERY 11".to_vec())]);
        assert_eq!(server.requests[1].last_command, 2);
    }

    #[test]
    fn gateway_commands() {
        let mut g = gw(MemStore::default(), 10);
        let (mut radio, mut server) = (FakeRadio::default(), FakeServer::default());
        server.gateway = vec![GatewayCommand::TxPower { dbm: 14 }, GatewayCommand::Reboot];
        let out = g.tick(0, 0, &mut radio, &mut server);
        assert_eq!(radio.power, Some(14));
        assert!(out.reboot);
    }

    #[test]
    fn beacon_uses_reply_offset() {
        let mut g = gw(MemStore::default(), 10);
        let (mut radio, mut server) = (FakeRadio::default(), FakeServer::default());
        g.tick(0, 1_765_219_445_000, &mut radio, &mut server);
        assert_eq!(radio.sent, vec![(0xFFFF, vec![4, 0x69, 0x37, 0x1C, 0x75, 4])], "after the first sync: offset +1 h = 4 quarters");
        g.tick(30_000, 1_765_219_475_000, &mut radio, &mut server);
        assert_eq!(radio.sent.len(), 1, "not before the interval");
        g.tick(60_000, 1_765_219_505_000, &mut radio, &mut server);
        assert_eq!(radio.sent.len(), 2);
    }

    #[test]
    fn no_beacon_before_the_first_sync() {
        let mut g = gw(MemStore::default(), 10);
        let (mut radio, mut server) = (FakeRadio::default(), FakeServer { down: true, ..Default::default() });
        g.tick(0, 1_765_219_445_000, &mut radio, &mut server);
        assert!(radio.sent.is_empty(), "the time zone isn't known yet");
    }
}
