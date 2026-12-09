//! `POST /gateway/sync`: the gateway sends what it heard, the server answers
//! with what it stored and what to transmit.

use serde::{Deserialize, Serialize};

/// Gateway → server, once a second.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncRequest {
    /// The gateway's LoRa address, which identifies it.
    pub gateway: u16,
    pub version: String,
    pub battery_pct: Option<u8>,
    /// Acked punches the server hasn't confirmed yet, oldest first.
    pub punches: Vec<QueuedPunch>,
    /// Every other frame heard since the last sync.
    pub frames: Vec<RelayedFrame>,
    /// The highest command id this gateway has transmitted.
    pub last_command: u64,
    /// The server start `last_command` belongs to (the `epoch` of its last
    /// reply); None until the first reply.
    #[serde(default)]
    pub epoch: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueuedPunch {
    /// Gateway-local, increasing; the server confirms by it.
    pub seq: u64,
    /// The radio sender (the node, or the last relay).
    pub src: u16,
    pub rssi: Option<i16>,
    /// How long ago it was heard.
    pub age_ms: u64,
    /// The PUNCH frame's bytes.
    pub hex: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelayedFrame {
    pub src: u16,
    pub rssi: Option<i16>,
    pub age_ms: u64,
    pub hex: String,
}

/// Server → gateway.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncReply {
    /// Punch seqs the server has stored: the gateway deletes them.
    pub stored: Vec<u64>,
    /// Frames to transmit, in order.
    pub commands: Vec<OutCommand>,
    /// For the gateway itself.
    pub gateway: Vec<GatewayCommand>,
    /// The server's clock (the beacon's time when the gateway has no NTP).
    pub unix_ms: i64,
    /// The server's UTC offset (the beacon's time zone).
    pub utc_offset_s: i32,
    /// Identifies this server start: command ids count from 1 again after a
    /// restart, so a gateway seeing a new epoch forgets the old ids.
    #[serde(default)]
    pub epoch: u64,
    /// The newest command id so far: a gateway that has just started begins
    /// after it instead of repeating commands already sent.
    #[serde(default)]
    pub latest_command: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutCommand {
    pub id: u64,
    pub dest: u16,
    pub hex: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum GatewayCommand {
    /// Fetch and install the published firmware (ESP32 gateways).
    Update { force: bool },
    Reboot,
    TxPower { dbm: i8 },
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn from_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_json_roundtrip() {
        let req = SyncRequest {
            gateway: 1,
            version: "0.6.0+abc".into(),
            battery_pct: Some(80),
            punches: vec![QueuedPunch { seq: 7, src: 10, rssi: Some(-97), age_ms: 1200, hex: "01000a".into() }],
            frames: vec![RelayedFrame { src: 11, rssi: None, age_ms: 5, hex: "03".into() }],
            last_command: 3,
            epoch: Some(9),
        };
        let back: SyncRequest = serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
        assert_eq!(back, req);
        let reply = SyncReply {
            stored: vec![7],
            commands: vec![OutCommand { id: 4, dest: 10, hex: "434647".into() }],
            gateway: vec![GatewayCommand::Update { force: true }, GatewayCommand::Reboot, GatewayCommand::TxPower { dbm: 14 }],
            unix_ms: 1_765_219_445_000,
            utc_offset_s: 3600,
            epoch: 9,
            latest_command: 4,
        };
        let json = serde_json::to_string(&reply).unwrap();
        assert!(json.contains(r#"{"cmd":"update","force":true}"#), "{json}");
        assert!(json.contains(r#"{"cmd":"reboot"}"#) && json.contains(r#"{"cmd":"tx_power","dbm":14}"#), "{json}");
        assert_eq!(serde_json::from_str::<SyncReply>(&json).unwrap(), reply);
    }

    #[test]
    fn older_messages_without_epoch_still_parse() {
        let req: SyncRequest = serde_json::from_str(r#"{"gateway":1,"version":"x","battery_pct":null,"punches":[],"frames":[],"last_command":0}"#).unwrap();
        assert_eq!(req.epoch, None);
        let reply: SyncReply = serde_json::from_str(r#"{"stored":[],"commands":[],"gateway":[],"unix_ms":0,"utc_offset_s":0}"#).unwrap();
        assert_eq!(reply.epoch, 0);
    }

    #[test]
    fn hex_roundtrip() {
        assert_eq!(to_hex(&[0x01, 0xab, 0x00]), "01ab00");
        assert_eq!(from_hex("01ab00"), Some(vec![0x01, 0xab, 0x00]));
        assert_eq!(from_hex("01A"), None);
        assert_eq!(from_hex("zz"), None);
    }
}
