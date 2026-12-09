//! A gateway's network: Wi-Fi kept connected (the networks from its
//! settings), internet time (SNTP), and the HTTP sync with the server.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

pub struct Net {
    wifi: BlockingWifi<EspWifi<'static>>,
    nets: Vec<WifiNet>,
    sntp: Option<EspSntp<'static>>,
}

impl Net {
    pub fn new(modem: Modem, sysloop: EspSystemEventLoop, nets: Vec<WifiNet>) -> anyhow::Result<Self> {
        let driver = EspWifi::new(modem, sysloop.clone(), None)?;
        let wifi = BlockingWifi::wrap(driver, sysloop)?;
        Ok(Self { wifi, nets, sntp: None })
    }

    pub fn connected(&self) -> bool {
        self.wifi.is_connected().unwrap_or(false)
    }

    /// Joins the first network that answers when not connected; starts
    /// internet time once. Each try is bounded by BlockingWifi's timeouts.
    pub fn ensure_connected(&mut self) -> bool {
        if self.connected() {
            return true;
        }
        for n in self.nets.clone() {
            let config = Configuration::Client(ClientConfiguration {
                ssid: match n.ssid.as_str().try_into() {
                    Ok(s) => s,
                    Err(_) => continue,
                },
                password: match n.pass.as_str().try_into() {
                    Ok(p) => p,
                    Err(_) => continue,
                },
                auth_method: if n.pass.is_empty() { AuthMethod::None } else { AuthMethod::WPA2Personal },
                ..Default::default()
            });
            let joined = self
                .wifi
                .set_configuration(&config)
                .and_then(|_| if self.wifi.is_started()? { Ok(()) } else { self.wifi.start() })
                .and_then(|_| self.wifi.connect())
                .and_then(|_| self.wifi.wait_netif_up());
            match joined {
                Ok(()) => {
                    log::info!("gateway: joined Wi-Fi {}", n.ssid);
                    if self.sntp.is_none() {
                        self.sntp = EspSntp::new_default().map_err(|e| log::warn!("SNTP didn't start: {e:?}")).ok();
                    }
                    return true;
                }
                Err(e) => {
                    log::warn!("gateway: couldn't join Wi-Fi {}: {:?}", n.ssid, e);
                    let _ = self.wifi.disconnect();
                }
            }
        }
        false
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
