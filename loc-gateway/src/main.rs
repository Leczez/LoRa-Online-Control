//! `loc-gateway`: the Pi with its wired radio as a LoRa gateway.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::Parser;
use loc_gateway_core::gateway::{Gateway, GatewayConfig, SyncClient};
use loc_gateway::radio::RadioSettings;
use loc_gateway::store::SqliteStore;
use loc_gateway_core::sync::{SyncReply, SyncRequest};

#[derive(Parser, Debug)]
#[command(name = "loc-gateway", about = "The Pi as a LoRa gateway for the LoRa Online Control server")]
struct Args {
    /// This gateway's LoRa address: what its nodes send to.
    #[arg(long, env = "LOC_GW_ADDR", default_value_t = 1)]
    addr: u16,
    /// The LoRa Online Control server.
    #[arg(long, env = "LOC_GW_SERVER_URL", default_value = "http://127.0.0.1:8080")]
    server_url: String,
    /// Must equal the server's LOC_GATEWAY_KEY.
    #[arg(long, env = "LOC_GW_KEY")]
    key: String,
    #[arg(long, env = "LOC_GW_QUEUE_DB", default_value = "/var/lib/loc-gateway/queue.db")]
    queue_db: String,
    #[arg(long, env = "LOC_GW_RESET_PIN", default_value_t = 25)]
    reset_pin: u8,
    #[arg(long, env = "LOC_GW_DIO0_PIN")]
    dio0_pin: Option<u8>,
    /// In MHz.
    #[arg(long, env = "LOC_GW_FREQ", default_value_t = 433.92)]
    freq: f64,
    #[arg(long, env = "LOC_GW_SF", default_value_t = 12)]
    sf: u8,
    #[arg(long, env = "LOC_GW_BW_HZ", default_value_t = 125_000)]
    bw_hz: u32,
    #[arg(long, env = "LOC_GW_CR", default_value_t = 5)]
    cr: u8,
    #[arg(long, env = "LOC_GW_SYNC_WORD", default_value_t = 18)]
    sync_word: u8,
    /// dBm (2-20); 10 is the EU limit at 433 MHz.
    #[arg(long, env = "LOC_GW_POWER", default_value_t = 10)]
    power: u8,
    /// Seconds between beacons; 0 = off.
    #[arg(long, env = "LOC_GW_BEACON_INTERVAL", default_value_t = 60)]
    beacon_interval: u64,
    /// Punches kept for the server at most.
    #[arg(long, env = "LOC_GW_QUEUE_CAPACITY", default_value_t = 100_000)]
    queue_capacity: usize,
}

struct HttpClient {
    url: String,
    key: String,
}

impl SyncClient for HttpClient {
    fn sync(&mut self, req: &SyncRequest) -> Result<SyncReply, String> {
        let resp = ureq::post(&self.url)
            .timeout(Duration::from_secs(5))
            .set("X-Gateway-Key", &self.key)
            .send_json(req)
            .map_err(|e| e.to_string())?;
        resp.into_json().map_err(|e| e.to_string())
    }
}

fn load_env_file(path: &str) {
    if let Ok(content) = std::fs::read_to_string(path) {
        for line in content.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
            if let Some((k, v)) = line.split_once('=') {
                if std::env::var(k.trim()).is_err() {
                    unsafe { std::env::set_var(k.trim(), v.trim()) };
                }
            }
        }
    }
}

fn main() -> anyhow::Result<()> {
    load_env_file("/etc/loc-gateway/env");
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .target(env_logger::Target::Stderr)
        .format_timestamp(None)
        .init();
    let args = Args::parse();
    log::info!("loc-gateway {} starting: address {}, server {}", loc_gateway::VERSION, args.addr, args.server_url);
    let settings = RadioSettings {
        addr: args.addr,
        freq_mhz: args.freq,
        sf: args.sf,
        bw_hz: args.bw_hz,
        cr: args.cr,
        sync_word: args.sync_word,
        power: args.power,
        reset_pin: args.reset_pin,
        dio0_pin: args.dio0_pin,
    };
    loc_gateway::radio::config(&settings)?; // settings checked before touching hardware
    let mut radio = loop {
        match loc_gateway::radio::open(&settings) {
            Ok(r) => break r,
            Err(e) => {
                log::warn!("radio module not responding ({e}), retrying in 5 s");
                std::thread::sleep(Duration::from_secs(5));
            }
        }
    };
    log::info!("radio module ready");
    let store = SqliteStore::open(std::path::Path::new(&args.queue_db))?;
    let mut gateway = Gateway::new(
        GatewayConfig { addr: args.addr, beacon_interval_ms: args.beacon_interval * 1000, version: loc_gateway::VERSION.into() },
        store,
        args.queue_capacity,
    );
    let mut client = HttpClient { url: format!("{}/gateway/sync", args.server_url.trim_end_matches('/')), key: args.key };
    let start = Instant::now();
    let mut last_check = Instant::now();
    loop {
        let unix_ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
        // The Pi's clock is NTP-synced.
        let out = gateway.tick(start.elapsed().as_millis() as u64, Some(unix_ms), radio.as_mut(), &mut client);
        if out.update.is_some() {
            log::warn!("update requested: the Pi gateway is updated with scripts/deploy.py");
        }
        if out.reboot {
            log::warn!("restart requested by the server");
            std::process::exit(0);
        }
        if last_check.elapsed() >= Duration::from_secs(60) {
            last_check = Instant::now();
            match radio.check_and_recover() {
                Ok(Some(what)) => log::warn!("radio had lost its settings ({what}); re-initialized"),
                Ok(None) => {}
                Err(e) => log::error!("radio check failed: {e}"),
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
