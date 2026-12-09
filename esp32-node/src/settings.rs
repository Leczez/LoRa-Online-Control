//! Everything a device can be set up with — role, number, target gateway,
//! server, Wi-Fi, radio — as the JSON the Bluetooth setup page reads and
//! writes (ble_setup.rs, setup-page/). Pure: host-tested; saved in NVS by
//! settings_store.rs.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How a secret is shown; sending it back keeps the old value.
pub const HIDDEN: &str = "•••";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Reads its SI master and sends punches to its gateway.
    Node,
    /// The radio for the server: acks punches, syncs over Wi-Fi.
    Gateway,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServerMode {
    /// The server on the local network (`local_url`).
    Local,
    /// The VPS relay (`vps_url`, `vps_key`).
    Vps,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WifiNet {
    pub ssid: String,
    pub pass: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RadioSettings {
    pub freq_hz: u32,
    pub sf: u8,
    pub bw_hz: u32,
    pub cr: u8,
    pub sync_word: u8,
    pub tx_power_dbm: i8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    pub role: Role,
    /// This device's LoRa address (node number).
    pub addr: u16,
    /// Node: the gateway it sends to.
    pub dest: u16,
    pub server_mode: ServerMode,
    pub local_url: String,
    pub vps_url: String,
    pub vps_key: String,
    pub gateway_key: String,
    /// Up to two networks, tried in order.
    pub wifi: Vec<WifiNet>,
    pub radio: RadioSettings,
}

const SUPPORTED_BW_HZ: [u32; 10] = [7_800, 10_400, 15_600, 20_800, 31_250, 41_700, 62_500, 125_000, 250_000, 500_000];

impl Settings {
    /// The settings as JSON; secrets as "•••" when `hide_secrets`.
    pub fn to_json(&self, hide_secrets: bool) -> String {
        let mut v = serde_json::to_value(self).unwrap_or(Value::Null);
        if hide_secrets {
            for key in ["vps_key", "gateway_key"] {
                v[key] = HIDDEN.into();
            }
            if let Some(nets) = v["wifi"].as_array_mut() {
                for n in nets {
                    n["pass"] = HIDDEN.into();
                }
            }
        }
        v.to_string()
    }

    /// These settings with `json`'s values applied: unknown keys ignored,
    /// "•••" keeps a secret, `radio` merged field by field. Validated.
    pub fn apply_json(&self, json: &str) -> Result<Settings, Vec<String>> {
        let incoming: Value = serde_json::from_str(json).map_err(|e| vec![format!("not valid JSON: {e}")])?;
        let Value::Object(incoming) = incoming else { return Err(vec!["expected a JSON object".into()]) };
        let mut v = serde_json::to_value(self).map_err(|e| vec![e.to_string()])?;
        for (key, val) in incoming {
            match key.as_str() {
                "vps_key" | "gateway_key" if val == HIDDEN => {}
                "radio" => {
                    if let (Some(dst), Value::Object(src)) = (v["radio"].as_object_mut(), val) {
                        for (k, x) in src {
                            if dst.contains_key(&k) {
                                dst.insert(k, x);
                            }
                        }
                    }
                }
                "wifi" => {
                    let mut nets = val;
                    if let Some(list) = nets.as_array_mut() {
                        for (i, n) in list.iter_mut().enumerate() {
                            if n["pass"] == HIDDEN {
                                n["pass"] = self.wifi.get(i).map(|w| w.pass.clone()).unwrap_or_default().into();
                            }
                        }
                    }
                    v["wifi"] = nets;
                }
                _ if v.get(&key).is_some() => v[&key] = val,
                _ => {}
            }
        }
        let next: Settings = serde_json::from_value(v).map_err(|e| vec![format!("bad value: {e}")])?;
        let errors = next.validate();
        if errors.is_empty() {
            Ok(next)
        } else {
            Err(errors)
        }
    }

    /// Why these settings can't be used (empty = fine).
    pub fn validate(&self) -> Vec<String> {
        let mut e = Vec::new();
        if !(1..=65534).contains(&self.addr) {
            e.push(format!("node number {} must be 1-65534", self.addr));
        }
        if self.role == Role::Node && self.dest == self.addr {
            e.push("the gateway's number (dest) can't be this node's own".into());
        }
        let r = &self.radio;
        if !(7..=12).contains(&r.sf) {
            e.push(format!("SF {} must be 7-12", r.sf));
        }
        if !(5..=8).contains(&r.cr) {
            e.push(format!("coding rate 4/{} must be 4/5-4/8", r.cr));
        }
        if !SUPPORTED_BW_HZ.contains(&r.bw_hz) {
            e.push(format!("bandwidth {} Hz isn't supported", r.bw_hz));
        }
        let mhz = r.freq_hz as f64 / 1e6;
        if !((410.0..=493.0).contains(&mhz) || (850.0..=930.0).contains(&mhz)) {
            e.push(format!("frequency {mhz} MHz is outside the radio's bands (410-493, 850-930)"));
        }
        if !(2..=20).contains(&r.tx_power_dbm) {
            e.push(format!("TX power {} dBm must be 2-20", r.tx_power_dbm));
        }
        if self.wifi.len() > 2 {
            e.push("at most 2 Wi-Fi networks".into());
        }
        for (name, url) in [("local server URL", &self.local_url), ("VPS URL", &self.vps_url)] {
            if !url.is_empty() && !url.starts_with("http://") && !url.starts_with("https://") {
                e.push(format!("{name} must start with http:// or https://"));
            }
        }
        e
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Settings {
        Settings {
            role: Role::Node,
            addr: 10,
            dest: 1,
            server_mode: ServerMode::Local,
            local_url: "http://lora-base-station.local:8080".into(),
            vps_url: "https://example.org".into(),
            vps_key: "vk".into(),
            gateway_key: "gk".into(),
            wifi: vec![WifiNet { ssid: "Home".into(), pass: "secret".into() }],
            radio: RadioSettings { freq_hz: 433_920_000, sf: 12, bw_hz: 125_000, cr: 5, sync_word: 18, tx_power_dbm: 10 },
        }
    }

    #[test]
    fn json_roundtrip_hides_secrets() {
        let json = sample().to_json(true);
        assert!(!json.contains("secret") && !json.contains("\"vk\"") && !json.contains("\"gk\""), "{json}");
        assert!(json.contains(HIDDEN));
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["role"], "node");
        assert_eq!(v["server_mode"], "local");
        assert_eq!(v["radio"]["sf"], 12);
        let full = sample().to_json(false);
        assert_eq!(sample().apply_json(&full).unwrap(), sample());
    }

    #[test]
    fn apply_keeps_hidden_secret() {
        let s = sample();
        let mut v: serde_json::Value = serde_json::from_str(&s.to_json(true)).unwrap();
        v["addr"] = 12.into();
        v["vps_key"] = "new".into();
        let got = s.apply_json(&v.to_string()).unwrap();
        assert_eq!(got.addr, 12);
        assert_eq!(got.vps_key, "new");
        assert_eq!(got.gateway_key, "gk", "\"•••\" keeps the old value");
        assert_eq!(got.wifi[0].pass, "secret");
    }

    #[test]
    fn apply_rejects_with_reasons() {
        let s = sample();
        let errs = s.apply_json(r#"{"dest": 10}"#).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("dest")), "{errs:?}");
        let errs = s.apply_json(r#"{"radio": {"sf": 13}}"#).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("SF")), "{errs:?}");
        let errs = s.apply_json(r#"{"radio": {"freq_hz": 433920000000}}"#).unwrap_err();
        assert!(!errs.is_empty());
        let errs = s.apply_json(r#"{"local_url": "lora-base-station:8080"}"#).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("http")), "{errs:?}");
        let three = r#"{"wifi": [{"ssid":"a","pass":"b"},{"ssid":"c","pass":"d"},{"ssid":"e","pass":"f"}]}"#;
        assert!(s.apply_json(three).is_err());
        assert!(s.apply_json("not json").is_err());
    }

    #[test]
    fn role_and_mode_parse() {
        let got = sample().apply_json(r#"{"role": "gateway", "server_mode": "vps", "addr": 1, "unknown": 5}"#).unwrap();
        assert_eq!((got.role, got.server_mode, got.addr), (Role::Gateway, ServerMode::Vps, 1));
        assert!(sample().apply_json(r#"{"role": "relay"}"#).is_err());
    }

    #[test]
    fn a_gateways_dest_is_not_checked() {
        let got = sample().apply_json(r#"{"role": "gateway", "addr": 1, "dest": 1}"#);
        assert!(got.is_ok(), "{got:?}");
    }

    #[test]
    fn defaults_from_build_are_valid() {
        let s = sample();
        assert_eq!(s.validate(), Vec::<String>::new());
    }
}
