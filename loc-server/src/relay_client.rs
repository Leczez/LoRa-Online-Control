//! Pulls remote gateways' punches from `loc-relay` (the VPS) and feeds them
//! through the same `GatewayHub` as local gateways: once a second one pull
//! carries what the hub confirmed and what it wants sent to each gateway, and
//! brings the next punches/frames. The relay key is the current competition ID.

use std::sync::Arc;
use std::time::Duration;

use loc_gateway_core::relay::{encode_key, valid_competition_id, Cleared, OutboxEntry, PullReply, PullRequest};
use loc_gateway_core::sync::{QueuedPunch, RelayedFrame, SyncRequest};

use crate::backend::SharedCompetitionId;
use crate::gateways::GatewayHub;

/// The relay, as the puller sees it (HTTP in production, direct in tests).
pub trait RelayLink {
    fn pull(&mut self, cid: &str, req: &PullRequest) -> Result<PullReply, String>;
    fn clear(&mut self, cid: &str) -> Result<Cleared, String>;
}

pub struct HttpRelay {
    pub url: String,
}

impl HttpRelay {
    fn endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.url.trim_end_matches('/'))
    }
}

impl RelayLink for HttpRelay {
    fn pull(&mut self, cid: &str, req: &PullRequest) -> Result<PullReply, String> {
        ureq::post(&self.endpoint("/relay/pull"))
            .set("X-Gateway-Key", &encode_key(cid))
            .timeout(Duration::from_secs(5))
            .send_json(req)
            .map_err(|e| e.to_string())?
            .into_json()
            .map_err(|e| e.to_string())
    }

    fn clear(&mut self, cid: &str) -> Result<Cleared, String> {
        ureq::post(&self.endpoint("/clear"))
            .set("X-Gateway-Key", &encode_key(cid))
            .timeout(Duration::from_secs(5))
            .call()
            .map_err(|e| e.to_string())?
            .into_json()
            .map_err(|e| e.to_string())
    }
}

pub struct Puller {
    hub: Arc<GatewayHub>,
    /// The competition the carried state belongs to.
    cid: Option<String>,
    confirm_punches: Vec<u64>,
    confirm_frames: Vec<u64>,
    outbox: Vec<OutboxEntry>,
    /// What is wrong with the relay link right now (None = fine). Logged when
    /// it changes, not every second.
    status: Option<String>,
}

/// Shared with the web server: what the page shows next to the relay button.
pub type RelayStatus = Arc<std::sync::Mutex<Option<String>>>;

impl Puller {
    pub fn new(hub: Arc<GatewayHub>) -> Self {
        Self { hub, cid: None, confirm_punches: Vec::new(), confirm_frames: Vec::new(), outbox: Vec::new(), status: None }
    }

    pub fn status(&self) -> Option<String> {
        self.status.clone()
    }

    fn set_status(&mut self, new: Option<String>) {
        if new != self.status {
            match &new {
                Some(msg) => log::warn!("relay: {msg}"),
                None => log::info!("relay: working again"),
            }
            self.status = new;
        }
    }

    pub fn has_carried_state(&self) -> bool {
        !(self.confirm_punches.is_empty() && self.confirm_frames.is_empty() && self.outbox.is_empty())
    }

    /// One cycle for competition `cid`. On a link error nothing is lost: what
    /// was to be sent is sent again next time.
    pub fn tick(&mut self, cid: &str, link: &mut dyn RelayLink) {
        if !valid_competition_id(cid) {
            self.set_status(Some(format!(
                "the competition ID \"{cid}\" can't be used with the relay: only letters (a-z, å, ä, ö), digits, . _ - and at most 64 characters. \
                 Change the competition ID here and on the remote gateways."
            )));
            return;
        }
        if self.cid.as_deref() != Some(cid) {
            // Items and epochs belong to the old competition's relay space.
            self.confirm_punches.clear();
            self.confirm_frames.clear();
            self.outbox.clear();
            self.cid = Some(cid.to_string());
        }
        let req = PullRequest {
            confirm_punches: self.confirm_punches.clone(),
            confirm_frames: self.confirm_frames.clone(),
            outbox: self.outbox.clone(),
        };
        let reply = match link.pull(cid, &req) {
            Ok(r) => r,
            Err(e) => {
                self.set_status(Some(format!("the relay can't be reached ({e}); remote gateways' punches wait there")));
                return;
            }
        };
        self.set_status(None);
        // The relay has them now.
        self.confirm_punches.clear();
        self.confirm_frames.clear();
        self.outbox.clear();
        for gw in reply.gateways {
            let sync = SyncRequest {
                gateway: gw.gateway,
                version: gw.version.clone(),
                battery_pct: gw.battery_pct,
                punches: gw
                    .punches
                    .iter()
                    .map(|p| QueuedPunch { seq: p.seq, src: p.src, rssi: p.rssi, age_ms: p.age_ms, hex: p.hex.clone() })
                    .collect(),
                frames: gw.frames.iter().map(|f| RelayedFrame { src: f.src, rssi: f.rssi, age_ms: f.age_ms, hex: f.hex.clone() }).collect(),
                last_command: gw.last_command,
                epoch: gw.epoch,
            };
            let hub_reply = self.hub.sync_trusted(sync, gw.fresh, true);
            self.confirm_punches.extend(gw.punches.iter().filter(|p| hub_reply.stored.contains(&p.seq)).map(|p| p.item));
            self.confirm_frames.extend(gw.frames.iter().map(|f| f.item));
            // What the hub wants sent to the gateway goes back with the next pull.
            // A gateway that didn't sync has nothing new for its reply, except
            // gateway-only commands the hub just handed out (they must not be lost).
            if gw.fresh || !hub_reply.gateway.is_empty() {
                self.outbox.push(OutboxEntry {
                    gateway: gw.gateway,
                    commands: hub_reply.commands,
                    gateway_cmds: hub_reply.gateway,
                    epoch: hub_reply.epoch,
                    latest_command: hub_reply.latest_command,
                    unix_ms: hub_reply.unix_ms,
                    utc_offset_s: hub_reply.utc_offset_s,
                });
            }
        }
    }

    /// Pulls once a second, for whatever the competition ID is at the time.
    pub fn spawn(hub: Arc<GatewayHub>, competition_id: SharedCompetitionId, url: String, interval: Duration, shared: RelayStatus) {
        std::thread::Builder::new()
            .name("relay-puller".into())
            .spawn(move || {
                let mut puller = Puller::new(hub);
                let mut link = HttpRelay { url };
                loop {
                    let cid = competition_id.lock().unwrap().clone();
                    puller.tick(&cid, &mut link);
                    *shared.lock().unwrap() = puller.status();
                    std::thread::sleep(interval);
                }
            })
            .expect("spawn relay puller");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loc_gateway_core::relay::{PullReply, RelayedGateway, RelayedPunch};
    use loc_gateway_core::sync::{to_hex, QueuedPunch, SyncRequest};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use crate::backend::Radio;
    use crate::gateways::{GatewayHub, GatewayRadio};

    const NOW: i64 = 1_765_219_445_000;
    const PUNCH: [u8; 15] = [1, 0, 10, 0, 1, 0, 0, 4, 210, 1, 31, 0, 0, 0x8c, 0xa0];

    /// The relay itself, called directly, with a switch to simulate an outage.
    struct LocalRelay {
        relay: Arc<loc_relay::relay::Relay>,
        down: bool,
        requests: Vec<(String, PullRequest)>,
    }
    impl LocalRelay {
        fn new() -> Self {
            Self { relay: Arc::new(loc_relay::relay::Relay::open_memory()), down: false, requests: Vec::new() }
        }
    }
    impl RelayLink for LocalRelay {
        fn pull(&mut self, cid: &str, req: &PullRequest) -> Result<PullReply, String> {
            self.requests.push((cid.to_string(), req.clone()));
            if self.down {
                return Err("connection refused".into());
            }
            self.relay.pull(cid, req.clone(), NOW).map_err(|e| format!("{e:?}"))
        }
        fn clear(&mut self, cid: &str) -> Result<Cleared, String> {
            self.relay.clear(cid).map_err(|e| format!("{e:?}"))
        }
    }

    /// Plays the daemon: stores every relayed punch it receives and acks it.
    struct Daemon {
        stop: Arc<AtomicBool>,
        stored: Arc<Mutex<Vec<Vec<u8>>>>,
        handle: Option<std::thread::JoinHandle<()>>,
    }
    impl Daemon {
        fn start(mut radio: GatewayRadio) -> Self {
            let (stop, stored) = (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(Vec::new())));
            let (s2, st2) = (Arc::clone(&stop), Arc::clone(&stored));
            let handle = std::thread::spawn(move || {
                while !s2.load(Ordering::Relaxed) {
                    while let Some(p) = radio.receive().unwrap() {
                        if p.payload.first() == Some(&1) && p.payload.len() >= 10 {
                            st2.lock().unwrap().push(p.payload.to_vec());
                            let origin = u16::from_be_bytes([p.payload[1], p.payload[2]]);
                            let card = u32::from_be_bytes([p.payload[5], p.payload[6], p.payload[7], p.payload[8]]);
                            radio.send(p.src_addr, &crate::protocol::encode_punch_ack(origin, card)).unwrap();
                        }
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            });
            Self { stop, stored, handle: Some(handle) }
        }
        fn stored(&self) -> usize {
            self.stored.lock().unwrap().len()
        }
    }
    impl Drop for Daemon {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn gw_sync(gateway: u16, punches: &[(u64, &[u8])], last_command: u64, epoch: Option<u64>) -> SyncRequest {
        SyncRequest {
            gateway,
            version: "0.6.0".into(),
            battery_pct: Some(77),
            punches: punches.iter().map(|(seq, b)| QueuedPunch { seq: *seq, src: 10, rssi: None, age_ms: 0, hex: to_hex(b) }).collect(),
            frames: vec![],
            last_command,
            epoch,
        }
    }

    fn setup() -> (Arc<GatewayHub>, Puller, LocalRelay, Daemon) {
        let hub = GatewayHub::new("local-key".into());
        let daemon = Daemon::start(GatewayRadio::new(Arc::clone(&hub)));
        (Arc::clone(&hub), Puller::new(hub), LocalRelay::new(), daemon)
    }

    fn relay_punches(link: &LocalRelay, cid: &str) -> usize {
        link.relay.clear_status(cid, NOW).unwrap().punches
    }

    #[test]
    fn tick_feeds_the_hub_and_confirms() {
        let (hub, mut puller, mut link, daemon) = setup();
        link.relay.sync("evt-1", gw_sync(1, &[(7, &PUNCH)], 0, None), NOW).unwrap();
        puller.tick("evt-1", &mut link);
        assert_eq!(daemon.stored(), 1, "stored once by the daemon");
        let s = &hub.status()[0];
        assert!(s.via_relay && s.id == 1 && s.version == "0.6.0");
        assert_eq!(relay_punches(&link, "evt-1"), 1, "the relay keeps it until the confirmation arrives");
        puller.tick("evt-1", &mut link);
        assert_eq!(relay_punches(&link, "evt-1"), 0, "confirmed, so deleted");
        assert_eq!(daemon.stored(), 1);
    }

    #[test]
    fn unreadable_relay_punch_is_dropped_like_a_local_one() {
        let (_hub, mut puller, mut link, daemon) = setup();
        link.relay.sync("evt-1", gw_sync(1, &[(1, &[1, 2, 3])], 0, None), NOW).unwrap();
        puller.tick("evt-1", &mut link);
        puller.tick("evt-1", &mut link);
        assert_eq!(daemon.stored(), 0);
        assert_eq!(relay_punches(&link, "evt-1"), 0, "confirmed and dropped, not offered forever");
    }

    #[test]
    fn link_error_keeps_state() {
        let (_hub, mut puller, mut link, daemon) = setup();
        link.relay.sync("evt-1", gw_sync(1, &[(7, &PUNCH)], 0, None), NOW).unwrap();
        puller.tick("evt-1", &mut link);
        link.down = true;
        puller.tick("evt-1", &mut link);
        puller.tick("evt-1", &mut link);
        assert_eq!(relay_punches(&link, "evt-1"), 1);
        link.down = false;
        puller.tick("evt-1", &mut link);
        let last = &link.requests.last().unwrap().1;
        assert_eq!(last.confirm_punches.len(), 1, "the confirmation was carried through the outage");
        assert_eq!(relay_punches(&link, "evt-1"), 0);
        assert_eq!(daemon.stored(), 1);
    }

    #[test]
    fn switching_competition_drops_old_state() {
        let (_hub, mut puller, mut link, _daemon) = setup();
        link.relay.sync("a", gw_sync(1, &[(7, &PUNCH)], 0, None), NOW).unwrap();
        puller.tick("a", &mut link);
        assert!(puller.has_carried_state());
        puller.tick("b", &mut link);
        let (cid, req) = link.requests.last().unwrap();
        assert_eq!(cid, "b");
        assert!(req.confirm_punches.is_empty() && req.confirm_frames.is_empty() && req.outbox.is_empty(), "nothing from a is sent to b");
        assert_eq!(relay_punches(&link, "a"), 1, "a's punch was not confirmed by b's pull");
    }

    #[test]
    fn a_stale_gateway_entry_does_not_look_alive() {
        let (hub, mut puller, _link, _daemon) = setup();
        struct Canned(PullReply);
        impl RelayLink for Canned {
            fn pull(&mut self, _: &str, _: &PullRequest) -> Result<PullReply, String> {
                Ok(self.0.clone())
            }
            fn clear(&mut self, _: &str) -> Result<Cleared, String> {
                Ok(Cleared { punches: 0 })
            }
        }
        let reply = PullReply {
            gateways: vec![RelayedGateway {
                gateway: 2,
                version: String::new(),
                battery_pct: None,
                queued: 0,
                last_command: 0,
                epoch: None,
                fresh: false,
                punches: vec![RelayedPunch { item: 1, seq: 1, src: 10, rssi: None, age_ms: 0, hex: to_hex(&PUNCH) }],
                frames: vec![],
            }],
        };
        puller.tick("evt-1", &mut Canned(reply));
        assert!(!hub.any_connected(), "a gateway that stopped syncing ages on the Gateways card");
        assert!(GatewayRadio::new(Arc::clone(&hub)).accepts_punches_for(2));
    }

    #[test]
    fn an_id_the_relay_would_refuse_is_reported_not_pulled_forever() {
        let (_hub, mut puller, mut link, _daemon) = setup();
        puller.tick("spring cup", &mut link);
        assert!(link.requests.is_empty(), "no point asking the relay with a key it will refuse");
        let msg = puller.status().expect("the operator is told");
        assert!(msg.contains("spring cup") && msg.contains("letters"), "{msg}");
        puller.tick("spring-cup", &mut link);
        assert_eq!(puller.status(), None, "and it clears when the ID is fine");
    }

    #[test]
    fn a_relay_outage_is_reported_and_clears_on_recovery() {
        let (_hub, mut puller, mut link, _daemon) = setup();
        link.down = true;
        puller.tick("evt-1", &mut link);
        assert!(puller.status().unwrap().contains("relay"), "{:?}", puller.status());
        link.down = false;
        puller.tick("evt-1", &mut link);
        assert_eq!(puller.status(), None);
    }

    #[test]
    fn http_relay_sends_an_id_with_aao_encoded() {
        use loc_gateway_core::sync::{QueuedPunch, SyncRequest};
        let relay = Arc::new(loc_relay::relay::Relay::open_memory());
        let req = SyncRequest {
            gateway: 1,
            version: "x".into(),
            battery_pct: None,
            punches: vec![QueuedPunch { seq: 1, src: 10, rssi: None, age_ms: 0, hex: "01".into() }],
            frames: vec![],
            last_command: 0,
            epoch: None,
        };
        relay.sync("Vårcupen", req, NOW).unwrap();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let r2 = Arc::clone(&relay);
        std::thread::spawn(move || loc_relay::web::serve_on(server, r2));
        let mut link = HttpRelay { url: format!("http://{addr}") };
        let pulled = link.pull("Vårcupen", &PullRequest::default()).unwrap();
        assert_eq!(pulled.gateways[0].punches.len(), 1, "the relay found the punches under the decoded ID");
        assert_eq!(link.clear("Vårcupen").unwrap(), Cleared { punches: 1 });
        assert_eq!(relay.clear_status("Vårcupen", NOW).unwrap().punches, 0);
    }

    #[test]
    fn commands_round_trip_to_the_gateway() {
        let (hub, mut puller, mut link, _daemon) = setup();
        let mut radio = GatewayRadio::new(Arc::clone(&hub));
        // The gateway syncs; the pull carries it to the hub (epoch None: fresh).
        link.relay.sync("evt-1", gw_sync(1, &[], 0, None), NOW).unwrap();
        puller.tick("evt-1", &mut link);
        radio.send(10, b"CFGQUERY 10").unwrap();
        // The outbox reaches the relay with the next pull; the gateway learns the hub's epoch.
        puller.tick("evt-1", &mut link);
        let reply = link.relay.sync("evt-1", gw_sync(1, &[], 0, None), NOW + 1000).unwrap();
        let hub_epoch = reply.epoch;
        // It echoes the epoch; the next pull lets the hub hand out the command.
        link.relay.sync("evt-1", gw_sync(1, &[], 0, Some(hub_epoch)), NOW + 2000).unwrap();
        puller.tick("evt-1", &mut link);
        puller.tick("evt-1", &mut link);
        let reply = link.relay.sync("evt-1", gw_sync(1, &[], 0, Some(hub_epoch)), NOW + 3000).unwrap();
        assert_eq!(reply.commands.len(), 1, "the hub's command reached the gateway through the relay");
        assert_eq!((reply.commands[0].dest, reply.commands[0].hex.as_str()), (10, to_hex(b"CFGQUERY 10").as_str()));
        assert_eq!(reply.epoch, hub_epoch);
    }
}
