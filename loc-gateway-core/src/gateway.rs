//! The gateway's loop, one `tick` at a time — the same for the Pi
//! (loc-gateway) and the ESP32 (esp32-node's gateway role). Hardware-free,
//! so the tests drive it with a fake radio, server and clock.

use crate::frames::{beacon, classify, config_ack, punch_ack, FrameBuffer, Incoming};
use crate::queue::{PunchList, PunchQueue, Push, QueueStore, StoredPunch};
use crate::sync::{from_hex, GatewayCommand, RelayedFrame, SyncReply, SyncRequest};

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
    /// The server asked for a restart.
    pub reboot: bool,
    /// The server asked for a firmware update (`Some(force)`); the ESP32
    /// gateway installs it, the Pi is updated by deploy.py.
    pub update: Option<bool>,
}

/// After 1, 2, 3, 4+ failed syncs in a row, wait this long before the
/// next: a failed sync blocks the radio loop for its timeout.
const BACKOFF_MS: [u64; 4] = [1_000, 5_000, 10_000, 30_000];

const SYNC_INTERVAL_MS: u64 = 1_000;
/// Punches per sync (the rest go in the next ones).
const PUNCHES_PER_SYNC: usize = 50;
/// Frames waiting for the server: live data, so bounded (200 or 10 min).
const MAX_FRAMES: usize = 200;
const MAX_FRAME_AGE_MS: u64 = 600_000;

pub struct Gateway<S: QueueStore, L: PunchList = Vec<StoredPunch>> {
    cfg: GatewayConfig,
    queue: PunchQueue<S, L>,
    frames: FrameBuffer,
    /// Drained from `frames` but not yet accepted by the server.
    unsent: Vec<RelayedFrame>,
    last_command: u64,
    /// The server start `last_command` belongs to.
    epoch: Option<u64>,
    last_sync_ms: Option<u64>,
    last_beacon_ms: Option<u64>,
    /// The server's UTC offset (the beacon's time zone), once synced.
    utc_offset_s: Option<i32>,
    /// The server's clock at a local time: the beacon's time when the
    /// gateway has no clock of its own (ESP32 without NTP yet).
    server_clock: Option<(i64, u64)>,
    failed_syncs: usize,
    battery_pct: Option<u8>,
}

impl<S: QueueStore> Gateway<S> {
    pub fn new(cfg: GatewayConfig, store: S, capacity: usize) -> Self {
        Self::with_list(cfg, store, Vec::new(), capacity)
    }
}

impl<S: QueueStore, L: PunchList> Gateway<S, L> {
    /// A gateway whose queued punches live in `list` (see `PunchList`).
    pub fn with_list(cfg: GatewayConfig, store: S, list: L, capacity: usize) -> Self {
        Self {
            cfg,
            queue: PunchQueue::with_list(store, list, capacity),
            frames: FrameBuffer::new(MAX_FRAMES, MAX_FRAME_AGE_MS),
            unsent: Vec::new(),
            last_command: 0,
            epoch: None,
            last_sync_ms: None,
            last_beacon_ms: None,
            utc_offset_s: None,
            server_clock: None,
            failed_syncs: 0,
            battery_pct: None,
        }
    }

    /// Reported to the server with every sync.
    pub fn set_battery(&mut self, pct: Option<u8>) {
        self.battery_pct = pct;
    }

    /// Punches waiting for the server (the ESP32's OLED shows it).
    pub fn queued(&self) -> usize {
        self.queue.len()
    }

    /// Whether the last sync succeeded.
    pub fn connected(&self) -> bool {
        self.failed_syncs == 0 && self.server_clock.is_some()
    }

    /// Handles what the radio heard, syncs once a second, transmits the
    /// server's commands and sends the beacon. `now_ms` is monotonic,
    /// `unix_ms` the wall clock when it's known (NTP), else the server's
    /// clock from the last sync is used.
    pub fn tick(&mut self, now_ms: u64, unix_ms: Option<i64>, radio: &mut dyn GwRadio, client: &mut dyn SyncClient) -> TickOutcome {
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
        let wait = match self.failed_syncs {
            0 => SYNC_INTERVAL_MS,
            n => BACKOFF_MS[(n - 1).min(BACKOFF_MS.len() - 1)],
        };
        if self.last_sync_ms.is_none_or(|t| now_ms.saturating_sub(t) >= wait) {
            self.last_sync_ms = Some(now_ms);
            if let Some(reply) = self.sync(now_ms, client) {
                self.utc_offset_s = Some(reply.utc_offset_s);
                self.server_clock = Some((reply.unix_ms, now_ms));
                if self.epoch != Some(reply.epoch) {
                    // First contact: start after what the server has already
                    // sent. A new epoch is a restarted server: its ids start over.
                    self.last_command = if self.epoch.is_none() { reply.latest_command } else { 0 };
                    self.epoch = Some(reply.epoch);
                }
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
                        GatewayCommand::Update { force } => out.update = Some(force),
                    }
                }
            }
        }
        if let Some(offset) = self.utc_offset_s {
            if self.cfg.beacon_interval_ms > 0
                && self.last_beacon_ms.is_none_or(|t| now_ms.saturating_sub(t) >= self.cfg.beacon_interval_ms)
            {
                self.last_beacon_ms = Some(now_ms);
                let unix_ms = unix_ms
                    .or(self.server_clock.map(|(server, at)| server + now_ms.saturating_sub(at) as i64))
                    .unwrap_or(0);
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
            battery_pct: self.battery_pct,
            punches: self.queue.pending(PUNCHES_PER_SYNC, now_ms),
            frames: self.unsent.clone(),
            last_command: self.last_command,
            epoch: self.epoch,
        };
        match client.sync(&req) {
            Ok(reply) => {
                self.failed_syncs = 0;
                self.unsent.clear();
                self.queue.confirm(&reply.stored);
                Some(reply)
            }
            Err(e) => {
                self.failed_syncs += 1;
                log::warn!("sync failed: {e} ({} punch(es) waiting)", self.queue.len());
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::MemStore;
    use crate::sync::{to_hex, GatewayCommand, OutCommand, SyncReply, SyncRequest};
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
        epoch: u64,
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
                commands: match req.epoch {
                    Some(e) if e == self.epoch.max(1) => self.commands.iter().filter(|c| c.id > req.last_command).cloned().collect(),
                    Some(_) => self.commands.clone(),
                    None => Vec::new(),
                },
                gateway: std::mem::take(&mut self.gateway),
                unix_ms: 1_765_219_445_000,
                utc_offset_s: 3600,
                epoch: self.epoch.max(1),
                latest_command: self.commands.iter().map(|c| c.id).max().unwrap_or(0),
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
        g.tick(0, Some(0), &mut radio, &mut server);
        assert_eq!(radio.sent, vec![(10, PACK.to_vec())]);
        assert_eq!(crate::queue::PunchQueue::new(store, 10).len(), 1, "saved before the ack");
    }

    #[test]
    fn full_queue_no_ack() {
        let mut g = gw(MemStore::default(), 0);
        let (mut radio, mut server) = (FakeRadio::default(), FakeServer { down: true, ..Default::default() });
        radio.inbox.push_back((10, None, PUNCH.to_vec()));
        g.tick(0, Some(0), &mut radio, &mut server);
        assert!(radio.sent.is_empty(), "no room: the node keeps it");
    }

    #[test]
    fn punch_for_another_address_is_relayed_not_acked() {
        let mut g = gw(MemStore::default(), 10);
        let (mut radio, mut server) = (FakeRadio::default(), FakeServer::default());
        let mut other = PUNCH;
        other[4] = 2; // dest 2
        radio.inbox.push_back((10, None, other.to_vec()));
        g.tick(0, Some(0), &mut radio, &mut server);
        assert!(sent(&radio).is_empty());
        assert_eq!(server.requests[0].frames[0].hex, to_hex(&other));
        assert!(server.requests[0].punches.is_empty());
    }

    #[test]
    fn version_gets_cack() {
        let mut g = gw(MemStore::default(), 10);
        let (mut radio, mut server) = (FakeRadio::default(), FakeServer::default());
        radio.inbox.push_back((10, None, b"VERSION 10 0.5.0".to_vec()));
        g.tick(0, Some(0), &mut radio, &mut server);
        assert_eq!(radio.sent[0], (10, b"CACK 10".to_vec()));
        assert_eq!(server.requests[0].frames[0].hex, to_hex(b"VERSION 10 0.5.0"), "also relayed");
    }

    #[test]
    fn confirmed_punches_deleted() {
        let store = MemStore::default();
        let mut g = gw(store.clone(), 10);
        let (mut radio, mut server) = (FakeRadio::default(), FakeServer::default());
        radio.inbox.push_back((10, None, PUNCH.to_vec()));
        g.tick(0, Some(0), &mut radio, &mut server);
        assert_eq!(server.requests[0].punches.len(), 1);
        assert_eq!(crate::queue::PunchQueue::new(store, 10).len(), 0);
    }

    #[test]
    fn server_down_punches_and_frames_kept() {
        let mut g = gw(MemStore::default(), 10);
        let (mut radio, mut server) = (FakeRadio::default(), FakeServer { down: true, ..Default::default() });
        radio.inbox.push_back((10, None, PUNCH.to_vec()));
        radio.inbox.push_back((11, None, vec![3, 0, 0, 0, 0]));
        for t in 0..5 {
            g.tick(t * 1000, Some(0), &mut radio, &mut server);
        }
        server.down = false;
        g.tick(6000, Some(0), &mut radio, &mut server);
        let last = server.requests.last().unwrap();
        assert_eq!(last.punches.len(), 1);
        assert_eq!(last.frames.len(), 1, "frames kept across failed syncs");
        assert_eq!(server.requests.len(), 3, "0 s, 1 s, then 5 s later (backing off)");
    }

    #[test]
    fn commands_transmitted_in_order_once() {
        let mut g = gw(MemStore::default(), 10);
        let (mut radio, mut server) = (FakeRadio::default(), FakeServer::default());
        g.tick(0, Some(0), &mut radio, &mut server);
        server.commands = vec![
            OutCommand { id: 1, dest: 10, hex: to_hex(b"CFGQUERY 10") },
            OutCommand { id: 2, dest: 11, hex: to_hex(b"CFGQUERY 11") },
        ];
        g.tick(1000, Some(0), &mut radio, &mut server);
        g.tick(2000, Some(0), &mut radio, &mut server);
        assert_eq!(sent(&radio), vec![(10, b"CFGQUERY 10".to_vec()), (11, b"CFGQUERY 11".to_vec())]);
        assert_eq!(server.requests[2].last_command, 2);
    }

    #[test]
    fn gateway_commands() {
        let mut g = gw(MemStore::default(), 10);
        let (mut radio, mut server) = (FakeRadio::default(), FakeServer::default());
        server.gateway = vec![GatewayCommand::TxPower { dbm: 14 }, GatewayCommand::Reboot];
        let out = g.tick(0, Some(0), &mut radio, &mut server);
        assert_eq!(radio.power, Some(14));
        assert!(out.reboot);
    }

    #[test]
    fn beacon_uses_reply_offset() {
        let mut g = gw(MemStore::default(), 10);
        let (mut radio, mut server) = (FakeRadio::default(), FakeServer::default());
        g.tick(0, Some(1_765_219_445_000), &mut radio, &mut server);
        assert_eq!(radio.sent, vec![(0xFFFF, vec![4, 0x69, 0x37, 0x1C, 0x75, 4])], "after the first sync: offset +1 h = 4 quarters");
        g.tick(30_000, Some(1_765_219_475_000), &mut radio, &mut server);
        assert_eq!(radio.sent.len(), 1, "not before the interval");
        g.tick(60_000, Some(1_765_219_505_000), &mut radio, &mut server);
        assert_eq!(radio.sent.len(), 2);
    }

    #[test]
    fn backs_off_while_the_server_is_unreachable() {
        let mut g = gw(MemStore::default(), 10);
        let (mut radio, mut server) = (FakeRadio::default(), FakeServer { down: true, ..Default::default() });
        for t in (0..=60_000).step_by(500) {
            g.tick(t, None, &mut radio, &mut server);
        }
        // Tries at 0, 1, 6, 16, 46 s: each failed sync blocks the radio loop
        // for its timeout, so a gateway mustn't spend its time on it.
        assert_eq!(server.requests.len(), 5, "{}", server.requests.len());
        server.down = false;
        g.tick(76_000, None, &mut radio, &mut server);
        g.tick(77_000, None, &mut radio, &mut server);
        assert_eq!(server.requests.len(), 7, "back to once a second");
    }

    #[test]
    fn beacon_falls_back_to_the_servers_clock() {
        let mut g = gw(MemStore::default(), 10);
        let (mut radio, mut server) = (FakeRadio::default(), FakeServer::default());
        g.tick(1_000, None, &mut radio, &mut server);
        // The server said 1_765_219_445_000 at local 1_000 ms, then becomes
        // unreachable: the beacon counts on from its clock.
        server.down = true;
        g.tick(61_000, None, &mut radio, &mut server);
        assert_eq!(radio.sent.iter().filter(|(d, _)| *d == 0xFFFF).count(), 2);
        assert_eq!(radio.sent.last().unwrap().1, vec![4, 0x69, 0x37, 0x1C, 0xB1, 4], "60 s later");
    }

    #[test]
    fn battery_and_update() {
        let mut g = gw(MemStore::default(), 10);
        let (mut radio, mut server) = (FakeRadio::default(), FakeServer::default());
        g.set_battery(Some(77));
        server.gateway = vec![GatewayCommand::Update { force: true }];
        let out = g.tick(0, None, &mut radio, &mut server);
        assert_eq!(server.requests[0].battery_pct, Some(77));
        assert_eq!(out.update, Some(true));
    }

    #[test]
    fn a_new_server_epoch_resets_the_command_ids() {
        let mut g = gw(MemStore::default(), 10);
        let (mut radio, mut server) = (FakeRadio::default(), FakeServer::default());
        server.commands = vec![OutCommand { id: 500, dest: 10, hex: to_hex(b"A") }];
        g.tick(0, None, &mut radio, &mut server);
        assert_eq!(server.requests[0].epoch, None, "a fresh gateway has seen no server yet");
        assert!(sent(&radio).is_empty(), "a fresh gateway doesn't repeat commands from before it started");
        // The server restarts: new epoch, ids from 1.
        server.epoch = 2;
        server.commands = vec![OutCommand { id: 1, dest: 10, hex: to_hex(b"B") }];
        g.tick(1000, None, &mut radio, &mut server);
        assert_eq!(server.requests[1].epoch, Some(1));
        assert_eq!(sent(&radio), vec![(10, b"B".to_vec())]);
        g.tick(2000, None, &mut radio, &mut server);
        assert_eq!(sent(&radio).len(), 1, "and only once");
    }

    #[test]
    fn no_beacon_before_the_first_sync() {
        let mut g = gw(MemStore::default(), 10);
        let (mut radio, mut server) = (FakeRadio::default(), FakeServer { down: true, ..Default::default() });
        g.tick(0, Some(1_765_219_445_000), &mut radio, &mut server);
        assert!(radio.sent.is_empty(), "the time zone isn't known yet");
    }
}
