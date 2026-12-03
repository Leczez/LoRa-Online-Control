//! Minimal port of `lora-server/src/protocol.rs`'s `Frame` — just the
//! variants esp32-node itself needs to understand. This node only
//! originates punches and doesn't relay Command/Ack frames for other nodes,
//! so the full `Frame` enum isn't needed here — just enough to recognize the
//! ack for our own outstanding send, to reply to a version query addressed
//! to us, to announce our own version once on boot, and (as of the
//! settings-mode addition) to receive a `Command` addressed to us and reply
//! with an `Ack`. See docs/protocols/lora_online_control_protocol.md,
//! "Punch Delivery", "Version Reporting", and "Command Packets".
//!
//! `Setting` mirrors lora-server's own enum of the same name exactly (same
//! variants, same wire encoding) — see its module doc comment for which
//! settings apply immediately versus only while in settings mode. This node
//! never originates a `Command`/`Ack` (only lora-server ever commands a
//! node, never the reverse), so unlike lora-server's `Frame::Command`/`Ack`
//! this only needs a parser for the former and an encoder for the latter.
//!
//! PACK is binary (see `parse_punch_ack`); VQUERY/VERSION/CACK stay plain
//! text — see docs/protocols/lora_online_control_protocol.md, "Wire
//! Format", for why only the high-frequency frames (PUNCH/PACK/HB) moved
//! off text.

// Wire tag byte for the binary PunchAck frame — must match lora-server's
// own protocol.rs::TAG_PUNCH_ACK exactly.
const TAG_PUNCH_ACK: u8 = 0x02;
const PUNCH_ACK_LEN: usize = 7;

/// Parses a binary PunchAck payload — must match `lora-server`'s
/// `encode_punch_ack` exactly, since that's what actually produces this on
/// the wire. Wire format: `[tag:1][node:u16][card_id:u32]`, big-endian.
pub fn parse_punch_ack(bytes: &[u8]) -> Option<(u16, u32)> {
    if bytes.len() != PUNCH_ACK_LEN || bytes[0] != TAG_PUNCH_ACK {
        return None;
    }
    let node = u16::from_be_bytes([bytes[1], bytes[2]]);
    let card_id = u32::from_be_bytes([bytes[3], bytes[4], bytes[5], bytes[6]]);
    Some((node, card_id))
}

/// Parses a `VQUERY <target>` wire payload — must match `lora-server`'s
/// `Frame::VersionQuery::encode()` format exactly.
pub fn parse_version_query(s: &str) -> Option<u16> {
    let rest = s.strip_prefix("VQUERY ")?;
    rest.trim().parse().ok()
}

/// Encodes a `VERSION <origin> <version>` wire payload — must match
/// `lora-server`'s `Frame::VersionReport::encode()` format exactly, since
/// that's what parses it on the other end. Used both for the unprompted
/// boot announcement and any reply to a `VQUERY`.
pub fn encode_version_report(origin: u16, version: &str) -> String {
    std::format!("VERSION {} {}", origin, version)
}

/// Parses a `CACK <target>` wire payload — must match `lora-server`'s
/// `Frame::ConfigAck::encode()` format exactly. Sent by the base station in
/// reply to every `VersionReport` it receives (including the unprompted
/// boot announcement below) — this node's proof that its current LoRa mode
/// is actually reaching the base station. See main.rs's boot-verification
/// logic and docs/protocols/lora_online_control_protocol.md, "RF
/// Parameters".
pub fn parse_config_ack(s: &str) -> Option<u16> {
    let rest = s.strip_prefix("CACK ")?;
    rest.trim().parse().ok()
}

/// Mirrors lora-server's own `Setting` enum exactly — see its module doc
/// comment (protocol.rs there) for the full rationale. `HeartbeatIntervalSecs`
/// and `TxPowerDbm` apply immediately, any time; the rest only apply while
/// this node is in settings mode (see main.rs's Command dispatch).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setting {
    HeartbeatIntervalSecs(u32),
    TxPowerDbm(i8),
    SettingsMode(bool),
    Addr(u16),
    Dest(u16),
    FreqHz(u32),
    SyncWord(u8),
    Sf(u8),
    BwHz(u32),
    Cr(u8),
    /// Send a synthetic one-punch card readout through the normal PUNCH
    /// path — applies immediately, any time. See lora-server's protocol.rs.
    TestPunch { card_id: u32, station: u8, time_s: u32 },
}

impl Setting {
    pub fn encode(&self) -> String {
        match self {
            Setting::HeartbeatIntervalSecs(v) => std::format!("hb_interval={}", v),
            Setting::TxPowerDbm(v) => std::format!("tx_power_dbm={}", v),
            Setting::SettingsMode(v) => std::format!("settings_mode={}", if *v { 1 } else { 0 }),
            Setting::Addr(v) => std::format!("addr={}", v),
            Setting::Dest(v) => std::format!("dest={}", v),
            Setting::FreqHz(v) => std::format!("freq_hz={}", v),
            Setting::SyncWord(v) => std::format!("sync_word={}", v),
            Setting::Sf(v) => std::format!("sf={}", v),
            Setting::BwHz(v) => std::format!("bw_hz={}", v),
            Setting::Cr(v) => std::format!("cr={}", v),
            Setting::TestPunch { card_id, station, time_s } => std::format!("testpunch={}/{}/{}", card_id, station, time_s),
        }
    }

    pub fn parse(s: &str) -> Option<Setting> {
        let (key, val) = s.split_once('=')?;
        match key {
            "hb_interval" => Some(Setting::HeartbeatIntervalSecs(val.parse().ok()?)),
            "tx_power_dbm" => Some(Setting::TxPowerDbm(val.parse().ok()?)),
            "settings_mode" => match val {
                "1" => Some(Setting::SettingsMode(true)),
                "0" => Some(Setting::SettingsMode(false)),
                _ => None,
            },
            "addr" => Some(Setting::Addr(val.parse().ok()?)),
            "dest" => Some(Setting::Dest(val.parse().ok()?)),
            "freq_hz" => Some(Setting::FreqHz(val.parse().ok()?)),
            "sync_word" => Some(Setting::SyncWord(val.parse().ok()?)),
            "sf" => Some(Setting::Sf(val.parse().ok()?)),
            "bw_hz" => Some(Setting::BwHz(val.parse().ok()?)),
            "cr" => Some(Setting::Cr(val.parse().ok()?)),
            "testpunch" => {
                let mut f = val.split('/');
                let card_id = f.next()?.parse().ok()?;
                let station = f.next()?.parse().ok()?;
                let time_s: u32 = f.next()?.parse().ok()?;
                if f.next().is_some() || time_s >= 86_400 {
                    return None;
                }
                Some(Setting::TestPunch { card_id, station, time_s })
            }
            _ => None,
        }
    }
}

/// True when `new` is the same `(card_id, station, time_s)` test punch as the
/// last one queued — the commander resends a command until it sees the ack,
/// so a repeat must be re-acked but not queued a second time.
pub fn is_repeat_test_punch(last: Option<(u32, u8, u32)>, new: (u32, u8, u32)) -> bool {
    last == Some(new)
}

/// Parses a `CMD <target> <commander> <key>=<value>` wire payload — must
/// match lora-server's own `Frame::Command::encode()` format exactly.
pub fn parse_command(s: &str) -> Option<(u16, u16, Setting)> {
    let rest = s.strip_prefix("CMD ")?;
    let mut parts = rest.splitn(3, ' ');
    let target: u16 = parts.next()?.parse().ok()?;
    let commander: u16 = parts.next()?.parse().ok()?;
    let setting = Setting::parse(parts.next()?)?;
    Some((target, commander, setting))
}

/// Encodes an `ACK <origin> <commander> <key>=<value>` wire payload — must
/// match lora-server's own `Frame::Ack::encode()` format exactly, since
/// that's what parses it on the other end.
pub fn encode_ack(origin: u16, commander: u16, setting: Setting) -> String {
    std::format!("ACK {} {} {}", origin, commander, setting.encode())
}

/// Wraps `radio.receive`, packaging the raw payload bytes with the
/// sender/RSSI into the tuple `main.rs`'s loop consumes. Returns raw bytes,
/// not text — unlike before the wire-efficiency pass, a payload can now be
/// genuinely binary (PACK), so validating/converting to UTF-8 has to wait
/// until after the binary shapes have had a chance to match; see main.rs's
/// receive-loop dispatch and `parse_punch_ack` above. No longer strips a
/// shared deployment network ID (removed — the radio's own sync word
/// already guards against cross-talk with another deployment nearby, for
/// free, at the hardware level, checked during preamble detection before
/// the chip even demodulates a mismatched packet — see
/// docs/protocols/lora_online_control_protocol.md, "Network Identification"
/// and NodeConfig::sync_word).
pub fn receive_raw<R: sx127x::LoraRadio>(
    radio: &mut R,
) -> Result<Option<(u16, Option<i16>, Vec<u8>)>, R::Error> {
    let Some(pkt) = radio.receive()? else { return Ok(None) };
    Ok(Some((pkt.src_addr, pkt.rssi, pkt.payload.to_vec())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_testpunch_roundtrip() {
        let s = Setting::TestPunch { card_id: 511764, station: 31, time_s: 43200 };
        assert_eq!(s.encode(), "testpunch=511764/31/43200");
        assert_eq!(Setting::parse("testpunch=511764/31/43200"), Some(s));
    }

    #[test]
    fn test_testpunch_parse_rejects_bad() {
        assert_eq!(Setting::parse("testpunch=1/2"), None);
        assert_eq!(Setting::parse("testpunch=1/300/5"), None);
        assert_eq!(Setting::parse("testpunch=a/2/3"), None);
        assert_eq!(Setting::parse("testpunch=1/2/86400"), None);
    }

    #[test]
    fn test_command_frame_with_testpunch() {
        assert_eq!(
            parse_command("CMD 10 1 testpunch=511764/31/43200"),
            Some((10, 1, Setting::TestPunch { card_id: 511764, station: 31, time_s: 43200 }))
        );
    }

    #[test]
    fn repeat_test_punch_is_detected() {
        assert!(!is_repeat_test_punch(None, (1, 2, 3)));
        assert!(is_repeat_test_punch(Some((1, 2, 3)), (1, 2, 3)));
        assert!(!is_repeat_test_punch(Some((1, 2, 3)), (1, 2, 4)));
    }

    #[test]
    fn test_parse_punch_ack() {
        // node=12 (0x000C), card_id=123456 (0x0001E240) — matches
        // lora-server's own encode_punch_ack test vector exactly.
        let bytes = [TAG_PUNCH_ACK, 0x00, 0x0C, 0x00, 0x01, 0xE2, 0x40];
        assert_eq!(parse_punch_ack(&bytes), Some((12, 123456)));
    }

    #[test]
    fn test_parse_punch_ack_rejects_wrong_tag_or_length() {
        let mut wrong_tag = [TAG_PUNCH_ACK, 0x00, 0x0C, 0x00, 0x01, 0xE2, 0x40];
        wrong_tag[0] = 0xFF;
        assert_eq!(parse_punch_ack(&wrong_tag), None);
        assert_eq!(parse_punch_ack(b"HB"), None);
        assert_eq!(parse_punch_ack(&[TAG_PUNCH_ACK, 0x00, 0x0C]), None);
    }

    #[test]
    fn test_parse_version_query() {
        assert_eq!(parse_version_query("VQUERY 10"), Some(10));
    }

    #[test]
    fn test_parse_version_query_rejects_garbage() {
        assert_eq!(parse_version_query("VQUERY notanumber"), None);
        assert_eq!(parse_version_query("HB"), None);
    }

    #[test]
    fn test_encode_version_report() {
        assert_eq!(encode_version_report(10, "0.1.0+a1b2c3d4"), "VERSION 10 0.1.0+a1b2c3d4");
    }

    #[test]
    fn test_parse_config_ack() {
        assert_eq!(parse_config_ack("CACK 10"), Some(10));
    }

    #[test]
    fn test_parse_config_ack_rejects_garbage() {
        assert_eq!(parse_config_ack("CACK notanumber"), None);
        assert_eq!(parse_config_ack("HB"), None);
    }

    #[test]
    fn test_setting_round_trips_every_variant() {
        for setting in [
            Setting::HeartbeatIntervalSecs(30),
            Setting::TxPowerDbm(17),
            Setting::SettingsMode(true),
            Setting::SettingsMode(false),
            Setting::Addr(10),
            Setting::Dest(1),
            Setting::FreqHz(433_000_000),
            Setting::SyncWord(0x12),
            Setting::Sf(11),
            Setting::BwHz(125_000),
            Setting::Cr(5),
        ] {
            assert_eq!(Setting::parse(&setting.encode()), Some(setting));
        }
    }

    #[test]
    fn test_parse_command() {
        assert_eq!(parse_command("CMD 10 2 sf=11"), Some((10, 2, Setting::Sf(11))));
    }

    #[test]
    fn test_parse_command_rejects_garbage() {
        assert_eq!(parse_command("CMD notanumber 2 sf=11"), None);
        assert_eq!(parse_command("CMD 10 2 unknown=11"), None);
        assert_eq!(parse_command("CMD 10"), None);
        assert_eq!(parse_command("HB"), None);
    }

    #[test]
    fn test_encode_ack() {
        assert_eq!(encode_ack(10, 2, Setting::Sf(11)), "ACK 10 2 sf=11");
    }
}
