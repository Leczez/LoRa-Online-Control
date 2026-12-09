//! A gateway's network: Wi-Fi kept connected (the networks from its
//! settings), internet time (SNTP), and the HTTP sync with the server.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use embedded_svc::http::client::Client;
use embedded_svc::io::Write;
use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::hal::modem::Modem;
use esp_idf_svc::http::client::{Configuration as HttpConfig, EspHttpConnection};
use esp_idf_svc::sntp::EspSntp;
use esp_idf_svc::wifi::{AuthMethod, BlockingWifi, ClientConfiguration, Configuration, EspWifi};
use loc_gateway_core::gateway::SyncClient;
use loc_gateway_core::sync::{SyncReply, SyncRequest};

use crate::settings::WifiNet;

/// A sync that takes longer is given up (the radio loop waits for it).
const SYNC_TIMEOUT: Duration = Duration::from_secs(3);

/// How long a connection attempt may take before the next network is tried.
const JOIN_TIMEOUT: Duration = Duration::from_secs(15);

pub struct Net {
    wifi: BlockingWifi<EspWifi<'static>>,
    nets: Vec<WifiNet>,
    sntp: Option<EspSntp<'static>>,
    /// The network being joined (index into `nets`) and since when.
    joining: Option<(usize, Instant)>,
    /// The network last written to the Wi-Fi driver (it saves to flash).
    configured: Option<usize>,
    /// The network to try next.
    next: usize,
}

impl Net {
    pub fn new(modem: Modem, sysloop: EspSystemEventLoop, nets: Vec<WifiNet>) -> anyhow::Result<Self> {
        let driver = EspWifi::new(modem, sysloop.clone(), None)?;
        let wifi = BlockingWifi::wrap(driver, sysloop)?;
        Ok(Self { wifi, nets, sntp: None, joining: None, configured: None, next: 0 })
    }

    pub fn connected(&self) -> bool {
        self.wifi.is_connected().unwrap_or(false)
    }

    /// True when Wi-Fi is up and has an address. Never waits: when it isn't,
    /// it starts (or checks on) joining the next network and returns false,
    /// so the radio loop keeps listening while Wi-Fi comes back. Starts
    /// internet time once connected.
    pub fn ensure_connected(&mut self) -> bool {
        let up = self.connected() && self.wifi.wifi().sta_netif().is_up().unwrap_or(false);
        if up {
            if let Some((i, _)) = self.joining.take() {
                log::info!("gateway: joined Wi-Fi {}", self.nets[i].ssid);
            }
            if self.sntp.is_none() {
                self.sntp = EspSntp::new_default().map_err(|e| log::warn!("SNTP didn't start: {e:?}")).ok();
            }
            return true;
        }
        if self.nets.is_empty() {
            return false;
        }
        if let Some((i, since)) = self.joining {
            if since.elapsed() < JOIN_TIMEOUT {
                return false; // still joining
            }
            log::warn!("gateway: couldn't join Wi-Fi {} in {} s", self.nets[i].ssid, JOIN_TIMEOUT.as_secs());
            let _ = self.wifi.wifi_mut().disconnect();
        }
        let i = self.next % self.nets.len();
        self.next = i + 1;
        if let Err(e) = self.start_joining(i) {
            log::warn!("gateway: Wi-Fi {} didn't start: {e:?}", self.nets[i].ssid);
        }
        self.joining = Some((i, Instant::now()));
        false
    }

    fn start_joining(&mut self, i: usize) -> Result<(), esp_idf_svc::sys::EspError> {
        let n = &self.nets[i];
        if self.configured != Some(i) {
            let config = Configuration::Client(ClientConfiguration {
                ssid: n.ssid.as_str().try_into().map_err(|_| esp_idf_svc::sys::EspError::from_infallible::<{ esp_idf_svc::sys::ESP_ERR_INVALID_ARG }>())?,
                password: n.pass.as_str().try_into().map_err(|_| esp_idf_svc::sys::EspError::from_infallible::<{ esp_idf_svc::sys::ESP_ERR_INVALID_ARG }>())?,
                auth_method: if n.pass.is_empty() { AuthMethod::None } else { AuthMethod::WPA2Personal },
                ..Default::default()
            });
            self.wifi.wifi_mut().set_configuration(&config)?;
            self.configured = Some(i);
        }
        let wifi = self.wifi.wifi_mut();
        if !wifi.is_started()? {
            wifi.start()?;
        }
        wifi.connect()
    }
}

/// The wall clock, once internet time has set it (the ESP32 starts at 1970).
pub fn unix_ms_if_synced() -> Option<i64> {
    let ms = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_millis() as i64;
    (ms > 1_700_000_000_000).then_some(ms)
}

/// `POST <url>/gateway/sync` with the gateway key.
pub struct HttpSync<'a> {
    pub net: &'a mut Net,
    pub url: String,
    pub key: String,
}

impl SyncClient for HttpSync<'_> {
    fn sync(&mut self, req: &SyncRequest) -> Result<SyncReply, String> {
        if !self.net.ensure_connected() {
            return Err("no Wi-Fi".into());
        }
        let body = serde_json::to_vec(req).map_err(|e| e.to_string())?;
        let conn = EspHttpConnection::new(&HttpConfig {
            timeout: Some(SYNC_TIMEOUT),
            // HTTPS (a VPS) checks the server's certificate against the
            // bundled CA list.
            crt_bundle_attach: Some(esp_idf_svc::sys::esp_crt_bundle_attach),
            ..Default::default()
        })
        .map_err(|e| format!("{e:?}"))?;
        let mut client = Client::wrap(conn);
        let len = body.len().to_string();
        let headers = [("Content-Type", "application/json"), ("Content-Length", len.as_str()), ("X-Gateway-Key", self.key.as_str())];
        let url = format!("{}/gateway/sync", self.url.trim_end_matches('/'));
        let mut request = client.post(&url, &headers).map_err(|e| format!("{e:?}"))?;
        request.write_all(&body).map_err(|e| format!("{e:?}"))?;
        request.flush().map_err(|e| format!("{e:?}"))?;
        let mut resp = request.submit().map_err(|e| format!("{e:?}"))?;
        let status = resp.status();
        let mut out = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            match resp.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(e) => return Err(format!("{e:?}")),
            }
        }
        if status != 200 {
            return Err(format!("server answered {status}: {}", String::from_utf8_lossy(&out)));
        }
        serde_json::from_slice(&out).map_err(|e| e.to_string())
    }
}
