//! Firmware updates over Wi-Fi, triggered over LoRa (`Setting::Update`).
//! See docs/superpowers/specs/2026-12-05-ota-updates-design.md.
//!
//! `Updater::start` runs one update on its own thread while the main loop
//! keeps handling the radio and the SI master: join the home Wi-Fi (details
//! compiled in by build.rs from `ota.env`), ask lora-server for the
//! published version line, and — when newer or forced — stream the image
//! into the spare OTA slot, checking size and SHA-256, then mark it for the
//! next boot. Progress goes back to the main loop as `OtaEvent`s, which it
//! sends to the base as `OTA` frames; `ReadyToRestart` makes it restart.
//! Every way out stops Wi-Fi (the driver only exists during an update) and
//! leaves the running firmware untouched unless the new image is complete.
//!
//! After an OTA restart the new image is "pending verify" (bootloader
//! rollback, sdkconfig.defaults): main.rs calls `mark_running_valid` once
//! the radio is up and the main loop runs; a crash before that brings the
//! previous firmware back on the next boot.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use embedded_svc::http::client::Client;
use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::hal::modem::Modem;
use esp_idf_svc::http::client::{Configuration as HttpConfig, EspHttpConnection};
use esp_idf_svc::ota::EspOta;
use esp_idf_svc::wifi::{AuthMethod, BlockingWifi, ClientConfiguration, Configuration, EspWifi};
use sha2::{Digest, Sha256};

use crate::ota_meta;
use crate::protocol::OtaProgress;

const SSID: &str = env!("OTA_WIFI_SSID");
const PASS: &str = env!("OTA_WIFI_PASS");
const SSID2: &str = env!("OTA_WIFI_SSID2");
const PASS2: &str = env!("OTA_WIFI_PASS2");
const BASE_URL: &str = env!("OTA_BASE_URL");

/// The whole attempt, Wi-Fi join to finished image.
const ATTEMPT_LIMIT: Duration = Duration::from_secs(180);
/// Per HTTP request (connect and each read).
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
/// Download chunk; heap-allocated (see the stack-overflow lesson in
/// esp32-node's history — no big buffers on thread stacks).
const CHUNK: usize = 4096;
/// The update thread's stack: TLS-free HTTP + SHA-256 + Wi-Fi calls.
const STACK_SIZE: usize = 12 * 1024;

pub enum OtaEvent {
    Progress(OtaProgress),
    /// The new image is in place and marked for boot: restart now.
    ReadyToRestart,
}

pub struct Updater {
    modem: Arc<Mutex<Modem>>,
    sysloop: EspSystemEventLoop,
    running: Arc<AtomicBool>,
    running_version: &'static str,
}

impl Updater {
    // Unused in a wifi-config-portal build (the portal has the modem).
    #[cfg_attr(feature = "wifi-config-portal", allow(dead_code))]
    pub fn new(modem: Modem, sysloop: EspSystemEventLoop, running_version: &'static str) -> Self {
        Self { modem: Arc::new(Mutex::new(modem)), sysloop, running: Arc::new(AtomicBool::new(false)), running_version }
    }

    /// Whether this build has Wi-Fi details (ota.env had an SSID).
    pub fn enabled() -> bool {
        !SSID.is_empty()
    }

    /// Starts an update in the background. `false` = one is already
    /// running (the caller ignores the repeat).
    pub fn start(&self, force: bool, events: mpsc::Sender<OtaEvent>) -> bool {
        if self.running.swap(true, Ordering::SeqCst) {
            return false;
        }
        let (modem, sysloop, running, version) =
            (Arc::clone(&self.modem), self.sysloop.clone(), Arc::clone(&self.running), self.running_version);
        let worker_events = events.clone();
        let spawned = std::thread::Builder::new().name("ota".into()).stack_size(STACK_SIZE).spawn(move || {
            let deadline = Instant::now() + ATTEMPT_LIMIT;
            let outcome = {
                let mut modem = modem.lock().unwrap();
                run(&mut modem, sysloop, force, version, deadline, &worker_events)
            }; // Wi-Fi driver dropped here: stopped and de-initialised.
            let event = match outcome {
                Ok(Outcome::Installed) => OtaEvent::ReadyToRestart,
                Ok(Outcome::UpToDate(v)) => OtaEvent::Progress(OtaProgress::UpToDate(v)),
                Err(reason) => OtaEvent::Progress(OtaProgress::Failed(reason)),
            };
            let _ = worker_events.send(event);
            running.store(false, Ordering::SeqCst);
        });
        if let Err(e) = spawned {
            log::warn!("OTA thread didn't start: {:?}", e);
            self.running.store(false, Ordering::SeqCst);
            let _ = events.send(OtaEvent::Progress(OtaProgress::Failed("download")));
        }
        true
    }
}

/// Confirms the running image after an OTA restart (cancels rollback).
/// Harmless on an image flashed over USB.
pub fn mark_running_valid() {
    match EspOta::new().and_then(|mut ota| ota.mark_running_slot_valid()) {
        Ok(()) => log::info!("running firmware marked valid"),
        Err(e) => log::warn!("couldn't mark running firmware valid: {:?}", e),
    }
}

enum Outcome {
    Installed,
    UpToDate(String),
}

pub type Reason = &'static str;

fn run(
    modem: &mut Modem, sysloop: EspSystemEventLoop, force: bool, running_version: &str, deadline: Instant,
    events: &mpsc::Sender<OtaEvent>,
) -> Result<Outcome, Reason> {
    let mut wifi = join_wifi(modem, sysloop)?;
    let result = check_and_install(BASE_URL, force, running_version, deadline, events);
    if let Err(e) = wifi.stop() {
        log::warn!("Wi-Fi stop failed: {:?}", e);
    }
    result
}

/// A gateway's update, over the Wi-Fi it already has: `Ok(true)` = a new
/// image is installed (restart into it), `Ok(false)` = already up to date.
pub fn install_connected(base_url: &str, force: bool, running_version: &str) -> Result<bool, Reason> {
    let (tx, _rx) = mpsc::channel();
    let deadline = Instant::now() + ATTEMPT_LIMIT;
    match check_and_install(base_url, force, running_version, deadline, &tx)? {
        Outcome::Installed => Ok(true),
        Outcome::UpToDate(v) => {
            log::info!("OTA: {v} is already running");
            Ok(false)
        }
    }
}

fn check_and_install(
    base_url: &str, force: bool, running_version: &str, deadline: Instant, events: &mpsc::Sender<OtaEvent>,
) -> Result<Outcome, Reason> {
    {
        let _ = events.send(OtaEvent::Progress(OtaProgress::Checking));
        let line = http_get_text(&format!("{base_url}/firmware/esp32-node-{}", crate::board::NAME)).ok_or("server")?;
        let meta = ota_meta::parse_version_line(&line).ok_or("server")?;
        if meta.board != crate::board::NAME {
            log::warn!("OTA: server offers a {} image, this is a {} board", meta.board, crate::board::NAME);
            return Err("verify");
        }
        let newer = ota_meta::is_newer(&meta.version, running_version).ok_or("server")?;
        if !newer && !force {
            return Ok(Outcome::UpToDate(meta.version));
        }
        let _ = events.send(OtaEvent::Progress(OtaProgress::Downloading(meta.version.clone())));
        download(base_url, &meta, deadline)?;
        Ok(Outcome::Installed)
    }
}

/// Joins network 1, then network 2; each try is bounded by BlockingWifi's
/// own connect and IP timeouts (15 s each).
fn join_wifi(modem: &mut Modem, sysloop: EspSystemEventLoop) -> Result<BlockingWifi<EspWifi<'_>>, Reason> {
    let driver = EspWifi::new(modem, sysloop.clone(), None).map_err(|_| "wifi")?;
    let mut wifi = BlockingWifi::wrap(driver, sysloop).map_err(|_| "wifi")?;
    for (ssid, pass) in [(SSID, PASS), (SSID2, PASS2)] {
        if ssid.is_empty() {
            continue;
        }
        let config = Configuration::Client(ClientConfiguration {
            ssid: ssid.try_into().map_err(|_| "wifi")?,
            password: pass.try_into().map_err(|_| "wifi")?,
            auth_method: if pass.is_empty() { AuthMethod::None } else { AuthMethod::WPA2Personal },
            ..Default::default()
        });
        let joined = wifi
            .set_configuration(&config)
            .and_then(|_| if wifi.is_started()? { Ok(()) } else { wifi.start() })
            .and_then(|_| wifi.connect())
            .and_then(|_| wifi.wait_netif_up());
        match joined {
            Ok(()) => {
                log::info!("OTA: joined Wi-Fi {}", ssid);
                return Ok(wifi);
            }
            Err(e) => {
                log::warn!("OTA: couldn't join Wi-Fi {}: {:?}", ssid, e);
                let _ = wifi.disconnect();
            }
        }
    }
    let _ = wifi.stop();
    Err("wifi")
}

fn http_client() -> Option<Client<EspHttpConnection>> {
    let conn = EspHttpConnection::new(&HttpConfig {
        timeout: Some(HTTP_TIMEOUT),
        buffer_size: Some(CHUNK),
        ..Default::default()
    })
    .ok()?;
    Some(Client::wrap(conn))
}

/// A short text body (the version line), `None` on any error or non-200.
fn http_get_text(url: &str) -> Option<String> {
    let mut client = http_client()?;
    let mut resp = client.get(url).ok()?.submit().ok()?;
    if resp.status() != 200 {
        log::warn!("OTA: {} answered {}", url, resp.status());
        return None;
    }
    let mut body = Vec::new();
    let mut buf = [0u8; 128];
    loop {
        let n = resp.read(&mut buf).ok()?;
        if n == 0 || body.len() > 512 {
            break;
        }
        body.extend_from_slice(&buf[..n]);
    }
    String::from_utf8(body).ok()
}

/// Streams the image into the spare slot, checking size and SHA-256; on
/// any error the partial update is dropped (= aborted).
fn download(base_url: &str, meta: &ota_meta::VersionLine, deadline: Instant) -> Result<(), Reason> {
    // Erase the spare slot first (it takes seconds): starting the request
    // only afterwards keeps the server from waiting on an idle connection.
    let mut ota = EspOta::new().map_err(|_| "download")?;
    let mut update = ota.initiate_update().map_err(|_| "download")?;
    let mut client = http_client().ok_or("server")?;
    let url = format!("{base_url}/firmware/esp32-node-{}.bin", crate::board::NAME);
    let mut resp = client.get(&url).map_err(|_| "download")?.submit().map_err(|_| "download")?;
    if resp.status() != 200 {
        log::warn!("OTA: {} answered {}", url, resp.status());
        return Err("download");
    }
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; CHUNK];
    let mut total: u32 = 0;
    loop {
        if Instant::now() > deadline {
            return Err("timeout");
        }
        let n = resp.read(&mut buf).map_err(|_| "download")?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u32);
        if total > meta.size {
            return Err("verify");
        }
        hasher.update(&buf[..n]);
        update.write(&buf[..n]).map_err(|_| "download")?;
    }
    if total != meta.size || hasher.finalize()[..] != meta.sha256[..] {
        log::warn!("OTA: image mismatch ({} of {} bytes, or SHA-256)", total, meta.size);
        return Err("verify");
    }
    // Validates the image and marks the slot for the next boot.
    update.complete().map_err(|_| "verify")?;
    log::info!("OTA: {} installed ({} bytes)", meta.version, total);
    Ok(())
}
