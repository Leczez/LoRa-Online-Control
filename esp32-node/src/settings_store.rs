//! Settings in NVS. The node number, target gateway and radio stay in their
//! existing keys (config.rs — a 0.5.x node keeps its values, and the LoRa
//! "settings mode" keeps working); the rest (role, server, keys, Wi-Fi) is
//! one JSON entry. Defaults come from the build (ota.env).

use esp_idf_svc::nvs::{EspNvs, NvsDefault};
use serde::{Deserialize, Serialize};

use crate::config::{self, NodeConfig};
use crate::settings::{RadioSettings, Role, ServerMode, Settings, WifiNet};

const KEY_EXTRA: &str = "settings";

/// What NVS keeps besides NodeConfig and the TX power.
#[derive(Serialize, Deserialize)]
struct Extra {
    role: Role,
    server_mode: ServerMode,
    local_url: String,
    vps_url: String,
    vps_key: String,
    gateway_key: String,
    wifi: Vec<WifiNet>,
}

fn build_defaults() -> Extra {
    let mut wifi = Vec::new();
    for (ssid, pass) in [(env!("OTA_WIFI_SSID"), env!("OTA_WIFI_PASS")), (env!("OTA_WIFI_SSID2"), env!("OTA_WIFI_PASS2"))] {
        if !ssid.is_empty() {
            wifi.push(WifiNet { ssid: ssid.into(), pass: pass.into() });
        }
    }
    Extra {
        role: if env!("LOC_ROLE") == "gateway" { Role::Gateway } else { Role::Node },
        server_mode: ServerMode::Local,
        local_url: env!("OTA_BASE_URL").into(),
        vps_url: env!("LOC_VPS_URL").into(),
        vps_key: env!("LOC_VPS_KEY").into(),
        gateway_key: env!("LOC_GATEWAY_KEY").into(),
        wifi,
    }
}

/// The device's settings: saved values over the build's defaults.
pub fn load(nvs: &EspNvs<NvsDefault>, node_defaults: NodeConfig, tx_power_default: i8) -> Settings {
    let n = NodeConfig::load(nvs, node_defaults);
    let mut buf = [0u8; 2048];
    let extra = nvs
        .get_str(KEY_EXTRA, &mut buf)
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str::<Extra>(s).map_err(|e| log::warn!("saved settings unreadable, using defaults: {e}")).ok())
        .unwrap_or_else(build_defaults);
    Settings {
        role: extra.role,
        addr: n.addr,
        dest: n.dest,
        server_mode: extra.server_mode,
        local_url: extra.local_url,
        vps_url: extra.vps_url,
        vps_key: extra.vps_key,
        gateway_key: extra.gateway_key,
        wifi: extra.wifi,
        radio: RadioSettings {
            freq_hz: n.freq_hz,
            sf: n.sf,
            bw_hz: n.bw_hz,
            cr: n.cr,
            sync_word: n.sync_word,
            tx_power_dbm: config::load_tx_power(nvs, tx_power_default),
        },
    }
}

pub fn save(nvs: &mut EspNvs<NvsDefault>, s: &Settings) -> anyhow::Result<()> {
    NodeConfig::from_settings(s).save(nvs)?;
    config::save_tx_power(nvs, s.radio.tx_power_dbm)?;
    let extra = Extra {
        role: s.role,
        server_mode: s.server_mode,
        local_url: s.local_url.clone(),
        vps_url: s.vps_url.clone(),
        vps_key: s.vps_key.clone(),
        gateway_key: s.gateway_key.clone(),
        wifi: s.wifi.clone(),
    };
    nvs.set_str(KEY_EXTRA, &serde_json::to_string(&extra)?)?;
    Ok(())
}
