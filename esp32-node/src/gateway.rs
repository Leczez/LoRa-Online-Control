//! The device in its gateway role: it runs the gateway loop every gateway
//! shares (loc_gateway_core::gateway) with this board's radio, a punch
//! queue in NVS and Wi-Fi to the server. Never returns: an update or a
//! restart request restarts the device (the queue is in NVS, nothing lost).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::hal::modem::Modem;
use esp_idf_svc::nvs::{EspNvs, NvsDefault};
use loc_gateway_core::gateway::{Gateway, GatewayConfig, GwRadio, Heard};
use sx127x::{Config as RadioConfig, LoraRadio};

use crate::settings::{ServerMode, Settings};
use crate::{board, config, net, node_status, ota};

/// The board's radio as the gateway's.
struct BoardRadio {
    radio: board::Radio,
    config: RadioConfig,
    nvs: Arc<Mutex<EspNvs<NvsDefault>>>,
}

impl GwRadio for BoardRadio {
    fn send(&mut self, dest: u16, payload: &[u8]) -> Result<(), String> {
        self.radio.send(dest, payload).map_err(|e| format!("{e:?}"))
    }
    fn receive(&mut self) -> Result<Option<Heard>, String> {
        self.radio
            .receive()
            .map(|p| p.map(|p| (p.src_addr, p.rssi, p.payload.to_vec())))
            .map_err(|e| format!("{e:?}"))
    }
    fn set_tx_power(&mut self, dbm: i8) -> Result<(), String> {
        let dbm = dbm.clamp(*config::TX_POWER_RANGE_DBM.start(), *config::TX_POWER_RANGE_DBM.end());
        self.config.tx_power_dbm = dbm;
        self.radio.configure(&self.config).map_err(|e| format!("{e:?}"))?;
        config::save_tx_power(&mut self.nvs.lock().unwrap(), dbm).map_err(|e| format!("{e:?}"))?;
        log::info!("gateway: TX power {dbm} dBm (saved)");
        Ok(())
    }
    fn check_and_recover(&mut self) -> Result<Option<String>, String> {
        board::radio_check(&mut self.radio)
    }
}

pub struct Hardware {
    pub radio: board::Radio,
    pub radio_config: RadioConfig,
    pub battery: board::Battery,
    pub display: board::Display,
    pub modem: Modem,
    pub sysloop: EspSystemEventLoop,
    pub nvs: Arc<Mutex<EspNvs<NvsDefault>>>,
    /// When the device started (the Bluetooth setup window's countdown).
    pub boot: Instant,
}

pub fn run(settings: Settings, hw: Hardware, version: &'static str) -> ! {
    let Hardware { radio, radio_config, mut battery, mut display, modem, sysloop, nvs, boot } = hw;
    log::info!("gateway {} starting, server {:?}", settings.addr, settings.server_mode);
    let mut net = match net::Net::new(modem, sysloop, settings.wifi.clone()) {
        Ok(n) => n,
        Err(e) => {
            log::error!("gateway: Wi-Fi didn't start ({e:?}); restarting in 10 s");
            std::thread::sleep(Duration::from_secs(10));
            esp_idf_hal::reset::restart();
        }
    };
    net.ensure_connected();
    let (url, key) = match settings.server_mode {
        ServerMode::Local => (settings.local_url.clone(), settings.gateway_key.clone()),
        // The relay's key is the competition ID, which can have å ä ö: a header is ASCII.
        ServerMode::Vps => (settings.vps_url.clone(), loc_gateway_core::relay::encode_key(&settings.vps_key)),
    };
    let mut radio = BoardRadio { radio, config: radio_config, nvs: Arc::clone(&nvs) };
    // The queue of acked-but-unconfirmed punches is kept in PSRAM (psram_queue.rs).
    let mut gateway = Gateway::with_list(
        GatewayConfig { addr: settings.addr, beacon_interval_ms: 60_000, version: version.into() },
        crate::psram_queue::NoStore,
        crate::psram_queue::PsramPunches::new(),
        crate::psram_queue::CAPACITY,
    );
    // The running image works (radio and Wi-Fi are up): keep it. Without
    // this the bootloader rolls an updated gateway back at its next reset,
    // and ESP-IDF refuses a second update while the first is unconfirmed.
    crate::ota::mark_running_valid();
    let start = Instant::now();
    let (mut last_battery, mut last_display, mut last_check) = (Instant::now() - Duration::from_secs(60), Instant::now(), Instant::now());
    let mut battery_pct = None;
    loop {
        if last_battery.elapsed() >= Duration::from_secs(60) {
            last_battery = Instant::now();
            battery_pct = battery.read().0.map(|(pct, _)| pct);
            gateway.set_battery(battery_pct);
        }
        let now_ms = start.elapsed().as_millis() as u64;
        let out = {
            let mut client = net::HttpSync { net: &mut net, url: url.clone(), key: key.clone() };
            gateway.tick(now_ms, net::unix_ms_if_synced(), &mut radio, &mut client)
        };
        if let Some(force) = out.update {
            log::warn!("gateway: update requested (force={force})");
            match ota::install_connected(&settings.local_url, force, version) {
                Ok(true) => {
                    log::warn!("gateway: new firmware installed, restarting");
                    esp_idf_hal::reset::restart();
                }
                Ok(false) => {}
                Err(reason) => log::warn!("gateway: update failed: {reason}"),
            }
        }
        if out.reboot {
            log::warn!("gateway: restart requested by the server");
            esp_idf_hal::reset::restart();
        }
        if last_check.elapsed() >= Duration::from_secs(60) {
            last_check = Instant::now();
            match radio.check_and_recover() {
                Ok(Some(what)) => log::warn!("gateway: radio had lost its settings ({what}); re-initialized"),
                Ok(None) => {}
                Err(e) => log::warn!("gateway: radio check failed: {e}"),
            }
        }
        if last_display.elapsed() >= Duration::from_secs(1) {
            last_display = Instant::now();
            display.show_lines(node_status::gateway_lines(&node_status::GatewayView {
                addr: settings.addr,
                battery_pct,
                wifi: net.connected(),
                server_ok: gateway.connected(),
                queued: gateway.queued(),
                bt_left_s: crate::ble_setup::WINDOW.checked_sub(boot.elapsed()).map(|d| d.as_secs()),
            }));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
