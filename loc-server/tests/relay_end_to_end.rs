//! A punch's whole way through the relay: node → gateway → relay → local
//! server's puller → hub → daemon, and the confirmations back. Real gateway
//! loop (loc-gateway-core), real relay (loc-relay, SQLite), real puller and
//! hub; the radio is fake and a thread plays the daemon.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use loc_gateway_core::gateway::{Gateway, GatewayConfig, GwRadio, Heard, SyncClient};
use loc_gateway_core::queue::MemStore;
use loc_gateway_core::relay::{Cleared, PullReply, PullRequest};
use loc_gateway_core::sync::{SyncReply, SyncRequest};
use loc_relay::relay::Relay;
use loc_server::backend::Radio;
use loc_server::gateways::{GatewayHub, GatewayRadio};
use loc_server::relay_client::{Puller, RelayLink};

fn wall() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64
}

fn temp_db(name: &str) -> std::path::PathBuf {
    let base = std::env::var("CLAUDE_JOB_DIR").map(|d| std::path::PathBuf::from(d).join("tmp")).unwrap_or_else(|_| std::env::temp_dir());
    let dir = base.join(format!("loc-e2e-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("relay.db")
}

/// A PUNCH frame from node 10 to gateway 1 for `card`.
fn punch(card: u32) -> Vec<u8> {
    let mut p = vec![1, 0, 10, 0, 1, 0, 0, 0, 0, 1, 31, 0, 0, 0x8c, 0xa0];
    p[5..9].copy_from_slice(&card.to_be_bytes());
    p
}

#[derive(Default)]
struct FakeRadio {
    inbox: std::collections::VecDeque<Heard>,
    sent: Vec<(u16, Vec<u8>)>,
}
impl GwRadio for FakeRadio {
    fn send(&mut self, dest: u16, payload: &[u8]) -> Result<(), String> {
        self.sent.push((dest, payload.to_vec()));
        Ok(())
    }
    fn receive(&mut self) -> Result<Option<Heard>, String> {
        Ok(self.inbox.pop_front())
    }
    fn set_tx_power(&mut self, _: i8) -> Result<(), String> {
        Ok(())
    }
}

/// The gateway's connection to the relay (the internet), with an outage switch.
struct ToRelay {
    relay: Arc<Relay>,
    cid: String,
    down: bool,
}
impl SyncClient for ToRelay {
    fn sync(&mut self, req: &SyncRequest) -> Result<SyncReply, String> {
        if self.down {
            return Err("no internet".into());
        }
        self.relay.sync(&self.cid, req.clone(), wall()).map_err(|e| format!("{e:?}"))
    }
}

/// The local server's connection to the relay, with an outage switch.
struct Link {
    relay: Arc<Relay>,
    down: bool,
}
impl RelayLink for Link {
    fn pull(&mut self, cid: &str, req: &PullRequest) -> Result<PullReply, String> {
        if self.down {
            return Err("relay unreachable".into());
        }
        self.relay.pull(cid, req.clone(), wall()).map_err(|e| format!("{e:?}"))
    }
    fn clear(&mut self, cid: &str) -> Result<Cleared, String> {
        self.relay.clear(cid).map_err(|e| format!("{e:?}"))
    }
}

/// Plays the daemon: stores every punch the hub hands over and acks it.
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
                        radio.send(p.src_addr, &loc_server::protocol::encode_punch_ack(origin, card)).unwrap();
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        Self { stop, stored, handle: Some(handle) }
    }
    fn stored(&self) -> Vec<Vec<u8>> {
        self.stored.lock().unwrap().clone()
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

/// One gateway + one local server for one competition, on a shared relay.
struct Rig {
    cid: String,
    relay: Arc<Relay>,
    hub: Arc<GatewayHub>,
    hub_radio: GatewayRadio,
    puller: Puller,
    link: Link,
    daemon: Daemon,
    gateway: Gateway<MemStore>,
    radio: FakeRadio,
    client: ToRelay,
    ms: u64,
}

impl Rig {
    fn new(relay: Arc<Relay>, cid: &str) -> Rig {
        let hub = GatewayHub::new("local-key".into());
        Rig {
            cid: cid.into(),
            hub_radio: GatewayRadio::new(Arc::clone(&hub)),
            daemon: Daemon::start(GatewayRadio::new(Arc::clone(&hub))),
            puller: Puller::new(Arc::clone(&hub)),
            hub,
            link: Link { relay: Arc::clone(&relay), down: false },
            gateway: Gateway::new(GatewayConfig { addr: 1, beacon_interval_ms: 60_000, version: "0.6.0".into() }, MemStore::default(), 1000),
            radio: FakeRadio::default(),
            client: ToRelay { relay: Arc::clone(&relay), cid: cid.into(), down: false },
            relay,
            ms: 0,
        }
    }

    /// A node's punch is heard by the gateway.
    fn hear(&mut self, card: u32) {
        self.radio.inbox.push_back((10, Some(-90), punch(card)));
    }

    /// One second: the gateway's loop (acks, syncs), then the local server's pull.
    fn step(&mut self) {
        self.gateway_step();
        self.puller.tick(&self.cid, &mut self.link);
    }

    fn gateway_step(&mut self) {
        self.ms += 1000;
        self.gateway.tick(self.ms, Some(wall()), &mut self.radio, &mut self.client);
    }

    fn steps(&mut self, n: usize) {
        for _ in 0..n {
            self.step();
        }
    }

    fn acks(&self) -> usize {
        self.radio.sent.iter().filter(|(_, p)| p.first() == Some(&2)).count()
    }

    fn relay_punches(&self) -> usize {
        self.relay.clear_status(&self.cid, wall()).unwrap().punches
    }
}

#[test]
fn punch_reaches_the_server_and_every_queue_empties() {
    let mut rig = Rig::new(Arc::new(Relay::open_memory()), "spring-cup");
    rig.hear(1234);
    rig.steps(6);
    assert_eq!(rig.daemon.stored(), vec![punch(1234)], "stored exactly once");
    assert_eq!(rig.acks(), 1, "the gateway acked the node itself, once");
    assert_eq!(rig.gateway.queued(), 0, "the gateway's queue is empty");
    assert_eq!(rig.relay_punches(), 0, "the relay's too");
    assert!(rig.hub.status()[0].via_relay);
}

#[test]
fn pulled_twice_stored_once() {
    let mut rig = Rig::new(Arc::new(Relay::open_memory()), "spring-cup");
    rig.hear(1234);
    rig.gateway_step();
    rig.puller.tick(&rig.cid.clone(), &mut rig.link); // stored by the daemon; confirmation carried
    assert_eq!(rig.daemon.stored().len(), 1);
    // The local server crashes before sending the confirmation: a new puller.
    rig.puller = Puller::new(Arc::clone(&rig.hub));
    assert_eq!(rig.relay_punches(), 1, "the relay still holds it");
    rig.steps(4);
    assert_eq!(rig.daemon.stored().len(), 1, "the same punch pulled again reaches MeOS once");
    assert_eq!(rig.relay_punches(), 0, "and is confirmed this time");
}

#[test]
fn local_server_down_then_up_relay_restarted() {
    let path = temp_db("restart");
    let mut rig = Rig::new(Arc::new(Relay::open(&path).unwrap()), "spring-cup");
    for card in 1000..1030 {
        rig.hear(card);
        rig.gateway_step(); // the gateway syncs; no puller is running
    }
    rig.gateway_step();
    assert_eq!(rig.gateway.queued(), 0, "the relay confirmed them all");
    assert_eq!(rig.relay_punches(), 30);
    // The relay restarts (the VPS rebooted): same database file.
    drop(rig.link);
    rig.relay = Arc::new(Relay::open(&path).unwrap());
    rig.link = Link { relay: Arc::clone(&rig.relay), down: false };
    rig.client.relay = Arc::clone(&rig.relay);
    // The local server comes back.
    for _ in 0..4 {
        rig.puller.tick("spring-cup", &mut rig.link);
    }
    let stored = rig.daemon.stored();
    assert_eq!(stored.len(), 30, "all 30, none twice");
    assert_eq!(stored, (1000..1030).map(punch).collect::<Vec<_>>(), "in the order they were punched");
    assert_eq!(rig.relay_punches(), 0);
}

#[test]
fn relay_down_gateway_keeps_punches() {
    let mut rig = Rig::new(Arc::new(Relay::open_memory()), "spring-cup");
    rig.client.down = true;
    for card in 2000..2005 {
        rig.hear(card);
    }
    rig.steps(5);
    assert_eq!(rig.acks(), 5, "the gateway acks its nodes with the internet down");
    assert_eq!(rig.gateway.queued(), 5, "and keeps every punch");
    assert!(rig.daemon.stored().is_empty());
    rig.client.down = false;
    for _ in 0..80 {
        rig.step();
        if rig.gateway.queued() == 0 && rig.relay_punches() == 0 && rig.daemon.stored().len() == 5 {
            break;
        }
    }
    assert_eq!(rig.daemon.stored().len(), 5, "all stored, once each");
    assert_eq!(rig.gateway.queued(), 0);
}

#[test]
fn command_reaches_the_gateway() {
    let mut rig = Rig::new(Arc::new(Relay::open_memory()), "spring-cup");
    rig.steps(8); // the gateway and the hub learn each other's epoch
    rig.hub_radio.send(10, b"CFGQUERY 10").unwrap();
    for _ in 0..10 {
        rig.step();
    }
    let sent: Vec<_> = rig.radio.sent.iter().filter(|(d, p)| *d == 10 && p.as_slice() == b"CFGQUERY 10").collect();
    assert_eq!(sent.len(), 1, "transmitted once: {:?}", rig.radio.sent.iter().filter(|(d, _)| *d != 0xFFFF).collect::<Vec<_>>());
    rig.steps(10);
    let again = rig.radio.sent.iter().filter(|(_, p)| p.as_slice() == b"CFGQUERY 10").count();
    assert_eq!(again, 1, "and not repeated");
}

#[test]
fn two_competitions_one_relay() {
    let relay = Arc::new(Relay::open_memory());
    let mut a = Rig::new(Arc::clone(&relay), "event-a");
    let mut b = Rig::new(Arc::clone(&relay), "event-b");
    a.hear(111);
    b.hear(222);
    for _ in 0..6 {
        a.step();
        b.step();
    }
    assert_eq!(a.daemon.stored(), vec![punch(111)], "a's server has only a's punch");
    assert_eq!(b.daemon.stored(), vec![punch(222)], "b's only b's");
    assert_eq!(relay.clear_status("event-a", wall()).unwrap().punches, 0);
}

#[test]
fn clear_removes_unfetched_punches() {
    let mut rig = Rig::new(Arc::new(Relay::open_memory()), "spring-cup");
    for card in 3000..3005 {
        rig.hear(card);
    }
    rig.gateway_step();
    rig.gateway_step();
    assert_eq!(rig.relay_punches(), 5);
    assert_eq!(rig.link.clear("spring-cup").unwrap(), Cleared { punches: 5 });
    rig.steps(4);
    assert!(rig.daemon.stored().is_empty(), "nothing was fetched after the clear");
    // The gateway keeps working after a clear.
    rig.hear(3100);
    rig.steps(6);
    assert_eq!(rig.daemon.stored(), vec![punch(3100)]);
}

#[test]
fn nothing_is_confirmed_unless_the_server_stored_it() {
    let mut rig = Rig::new(Arc::new(Relay::open_memory()), "spring-cup");
    rig.hear(4000);
    rig.gateway_step();
    // The server can't store (its daemon is stuck): the relay must keep the punch.
    rig.daemon.stop.store(true, Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(50));
    for _ in 0..3 {
        rig.puller.tick("spring-cup", &mut rig.link);
    }
    assert_eq!(rig.relay_punches(), 1, "still on the relay: it was never stored");
    assert!(rig.daemon.stored().is_empty());
}
