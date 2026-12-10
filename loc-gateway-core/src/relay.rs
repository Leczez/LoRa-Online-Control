//! The messages between the local server and the relay (`loc-relay`):
//! `POST /relay/pull` and the clear page's calls. Gateways speak the
//! unchanged `crate::sync` protocol to the relay.

use serde::{Deserialize, Serialize};

/// A competition ID the relay accepts as a key: 1-64 characters of
/// `A-Za-z0-9._-`. The local server and the gateways' setup check it too, so a
/// wrong ID is reported where it is typed, not as a silent 401 every second.
pub fn valid_competition_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

use crate::sync::{GatewayCommand, OutCommand};

/// Local server → relay, once a second.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PullRequest {
    /// Relay punches the local server has stored: the relay deletes them.
    #[serde(default)]
    pub confirm_punches: Vec<u64>,
    /// Relayed frames the local server has handled.
    #[serde(default)]
    pub confirm_frames: Vec<u64>,
    /// What each gateway should get at its next sync with the relay.
    #[serde(default)]
    pub outbox: Vec<OutboxEntry>,
}

/// A reply for one gateway, worked out by the local server's `GatewayHub`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutboxEntry {
    pub gateway: u16,
    pub commands: Vec<OutCommand>,
    pub gateway_cmds: Vec<GatewayCommand>,
    pub epoch: u64,
    pub latest_command: u64,
    pub unix_ms: i64,
    pub utc_offset_s: i32,
}

/// Relay → local server.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PullReply {
    pub gateways: Vec<RelayedGateway>,
}

/// One gateway's latest sync with the relay and what it brought.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelayedGateway {
    pub gateway: u16,
    pub version: String,
    pub battery_pct: Option<u8>,
    pub queued: usize,
    pub last_command: u64,
    /// The server epoch the gateway last saw — None when that was the
    /// relay's own (or it has seen none), so the hub treats it as fresh.
    pub epoch: Option<u64>,
    /// It synced with the relay since the last pull.
    pub fresh: bool,
    pub punches: Vec<RelayedPunch>,
    pub frames: Vec<RelayedItem>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelayedPunch {
    /// The relay's number for this punch (what `confirm_punches` names).
    pub item: u64,
    /// The gateway's own seq.
    pub seq: u64,
    pub src: u16,
    pub rssi: Option<i16>,
    pub age_ms: u64,
    pub hex: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelayedItem {
    pub item: u64,
    pub src: u16,
    pub rssi: Option<i16>,
    pub age_ms: u64,
    pub hex: String,
}

/// What the clear page shows for one competition ID.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClearStatus {
    pub punches: usize,
    /// Stored on the relay, not yet fetched by the local server.
    pub unfetched: usize,
    pub gateways: Vec<GatewaySeen>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GatewaySeen {
    pub gateway: u16,
    pub last_sync_secs_ago: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cleared {
    pub punches: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::{GatewayCommand, OutCommand};

    #[test]
    fn pull_messages_roundtrip_json() {
        let req = PullRequest {
            confirm_punches: vec![1, 2],
            confirm_frames: vec![9],
            outbox: vec![OutboxEntry {
                gateway: 1,
                commands: vec![OutCommand { id: 4, dest: 10, hex: "434647".into() }],
                gateway_cmds: vec![GatewayCommand::Reboot],
                epoch: 77,
                latest_command: 4,
                unix_ms: 1_765_219_445_000,
                utc_offset_s: 3600,
            }],
        };
        assert_eq!(serde_json::from_str::<PullRequest>(&serde_json::to_string(&req).unwrap()).unwrap(), req);
        let reply = PullReply {
            gateways: vec![RelayedGateway {
                gateway: 1,
                version: "0.6.0".into(),
                battery_pct: Some(80),
                queued: 3,
                last_command: 4,
                epoch: Some(77),
                fresh: true,
                punches: vec![RelayedPunch { item: 5, seq: 7, src: 10, rssi: Some(-90), age_ms: 1200, hex: "01".into() }],
                frames: vec![RelayedItem { item: 6, src: 10, rssi: None, age_ms: 5, hex: "0a".into() }],
            }],
        };
        assert_eq!(serde_json::from_str::<PullReply>(&serde_json::to_string(&reply).unwrap()).unwrap(), reply);
        let status = ClearStatus { punches: 5, unfetched: 2, gateways: vec![GatewaySeen { gateway: 1, last_sync_secs_ago: 3 }] };
        assert_eq!(serde_json::from_str::<ClearStatus>(&serde_json::to_string(&status).unwrap()).unwrap(), status);
        assert_eq!(serde_json::from_str::<Cleared>(&serde_json::to_string(&Cleared { punches: 4 }).unwrap()).unwrap(), Cleared { punches: 4 });
    }

    #[test]
    fn competition_id_rule_is_shared() {
        for ok in ["spring-cup", "a.b_c-1", &"x".repeat(64)] {
            assert!(valid_competition_id(ok), "{ok}");
        }
        for bad in ["", &"x".repeat(65), "spring cup", "a/b", "Vårcupen", "a\n"] {
            assert!(!valid_competition_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn an_empty_pull_request_is_an_empty_object() {
        assert_eq!(serde_json::to_string(&PullRequest::default()).unwrap(), r#"{"confirm_punches":[],"confirm_frames":[],"outbox":[]}"#);
        assert_eq!(serde_json::from_str::<PullRequest>("{}").unwrap(), PullRequest::default());
    }
}
