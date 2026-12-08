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
    /// Ack, then restart. See lora-server's protocol.rs.
    Reboot,
    /// Ack, then fetch newer firmware over Wi-Fi and install it (`force`:
    /// also when not newer), reporting `OTA` frames. See ota.rs and
    /// lora-server's protocol.rs.
    Update { force: bool },
    /// Set the SI master's clock from this node's beacon-synced clock, then
    /// report `SICLOCK`. Wire: `siclock=1`.
    SetSiClock,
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
            Setting::Reboot => "reboot=1".to_string(),
            Setting::Update { force } => std::format!("update={}", if *force { "force" } else { "1" }),
            Setting::SetSiClock => "siclock=1".into(),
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
            "reboot" => (val == "1").then_some(Setting::Reboot),
            "siclock" => (val == "1").then_some(Setting::SetSiClock),
            "update" => match val {
                "1" => Some(Setting::Update { force: false }),
                "force" => Some(Setting::Update { force: true }),
                _ => None,
            },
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

/// Heartbeat: 5 base bytes `[tag 0x03][flags][battery %][battery mV,
/// big-endian]` (flags: 0x01 battery valid, 0x02 SI status known, 0x04 SI
/// connected), then one field per known value, `[type << 4 | length]
/// [value]`: type 1 = chip °C, type 2 = battery °C (each one signed byte),
/// type 3 = SI master clock offset (i16 s, big-endian).
/// Must match lora-server's parse_heartbeat, which skips field types it
/// doesn't know by their length — so new fields can be added here freely.
pub fn encode_heartbeat(
    battery: Option<(u8, u16)>, si_present: Option<bool>, chip_temp_c: Option<i8>, battery_temp_c: Option<i8>,
    si_clock_offset_s: Option<i16>,
) -> Vec<u8> {
    let mut flags = 0u8;
    let (pct, mv) = battery.map_or((0, 0), |b| {
        flags |= 0x01;
        b
    });
    if let Some(si) = si_present {
        flags |= 0x02;
        if si {
            flags |= 0x04;
        }
    }
    let mv = mv.to_be_bytes();
    let mut hb = vec![0x03, flags, pct, mv[0], mv[1]];
    for (field, value) in [(1u8, chip_temp_c), (2u8, battery_temp_c)] {
        if let Some(v) = value {
            hb.extend_from_slice(&[field << 4 | 1, v as u8]);
        }
    }
    if let Some(o) = si_clock_offset_s {
        let o = o.to_be_bytes();
        hb.extend_from_slice(&[3 << 4 | 2, o[0], o[1]]);
    }
    hb
}

/// Parses `CFGQUERY <target>` — must match lora-server's Frame::ConfigQuery.
pub fn parse_config_query(s: &str) -> Option<u16> {
    s.strip_prefix("CFGQUERY ")?.trim().parse().ok()
}

/// Parses `STATQUERY <target>` — must match lora-server's Frame::StatusQuery.
pub fn parse_status_query(s: &str) -> Option<u16> {
    s.strip_prefix("STATQUERY ")?.trim().parse().ok()
}

/// `CFG <origin> key=value ...` — lora-server's Frame::ConfigReport requires
/// all of: addr dest freq_hz sf bw_hz cr sync_word tx_power_dbm hb_interval.
pub fn encode_config_report(origin: u16, fields: &[(&str, u64)]) -> String {
    let kv: Vec<String> = fields.iter().map(|(k, v)| std::format!("{k}={v}")).collect();
    std::format!("CFG {} {}", origin, kv.join(" "))
}

/// `STAT <origin> bat=<pct>/<mv>|- si=<0|1|-> queue=<n> uptime=<secs>` —
/// must match lora-server's Frame::StatusReport.
pub fn encode_status_report(origin: u16, battery: Option<(u8, u16)>, si: Option<bool>, queue: usize, uptime_s: u64) -> String {
    std::format!(
        "STAT {} bat={} si={} queue={} uptime={}",
        origin,
        battery.map_or("-".to_string(), |(p, mv)| std::format!("{p}/{mv}")),
        si.map_or("-", |s| if s { "1" } else { "0" }),
        queue,
        uptime_s
    )
}

/// Longest ping path: originator plus up to 4 hops (same as lora-server).
pub const MAX_PING_PATH: usize = 5;

/// `PING`/`PONG` — same wire format and rules as lora-server's
/// Frame::Ping/Pong and ping_action (see that file for the full story).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PingFrame {
    Ping { seq: u16, path: Vec<u16>, rssis: Vec<Option<i16>> },
    Pong { seq: u16, path: Vec<u16>, rssis: Vec<Option<i16>> },
}

impl PingFrame {
    pub fn encode(&self) -> String {
        let (word, seq, path, rssis) = match self {
            PingFrame::Ping { seq, path, rssis } => ("PING", seq, path, rssis),
            PingFrame::Pong { seq, path, rssis } => ("PONG", seq, path, rssis),
        };
        let path_s = path.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(",");
        let rssi_s = if rssis.is_empty() {
            "-".to_string()
        } else {
            rssis.iter().map(|r| r.map_or("?".to_string(), |v| v.to_string())).collect::<Vec<_>>().join(",")
        };
        std::format!("{word} {seq} {path_s} {rssi_s}")
    }

    pub fn parse(s: &str) -> Option<PingFrame> {
        let (is_ping, rest) = match (s.strip_prefix("PING "), s.strip_prefix("PONG ")) {
            (Some(r), _) => (true, r),
            (_, Some(r)) => (false, r),
            _ => return None,
        };
        let mut parts = rest.split(' ');
        let seq: u16 = parts.next()?.parse().ok()?;
        let path: Vec<u16> = parts.next()?.split(',').map(|a| a.parse().ok()).collect::<Option<_>>()?;
        if !(2..=MAX_PING_PATH).contains(&path.len()) || path.windows(2).any(|w| w[0] == w[1]) {
            return None;
        }
        let r = parts.next()?;
        let rssis: Vec<Option<i16>> = if r == "-" {
            Vec::new()
        } else {
            r.split(',').map(|x| if x == "?" { Some(None) } else { x.parse().ok().map(Some) }).collect::<Option<_>>()?
        };
        if parts.next().is_some() || rssis.len() > 2 * (path.len() - 1) {
            return None;
        }
        Some(if is_ping { PingFrame::Ping { seq, path, rssis } } else { PingFrame::Pong { seq, path, rssis } })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PingAction {
    Ignore,
    Forward { to: u16, frame: PingFrame },
    Answer { to: u16, frame: PingFrame },
    /// Only the originator (a base station) completes a ping; a node never
    /// originates one, but the rule is the same.
    Done,
}

/// Same rules as lora-server's ping_action: act on a PING only where `me`
/// follows the sender in the path, on a PONG only where it precedes it.
pub fn ping_action(frame: &PingFrame, me: u16, sender: u16, rssi: Option<i16>) -> PingAction {
    match frame {
        PingFrame::Ping { seq, path, rssis } => {
            let Some(i) = (1..path.len()).find(|&i| path[i] == me && path[i - 1] == sender) else {
                return PingAction::Ignore;
            };
            let mut rssis = rssis.clone();
            rssis.push(rssi);
            if i == path.len() - 1 {
                PingAction::Answer { to: path[i - 1], frame: PingFrame::Pong { seq: *seq, path: path.clone(), rssis } }
            } else {
                PingAction::Forward { to: path[i + 1], frame: PingFrame::Ping { seq: *seq, path: path.clone(), rssis } }
            }
        }
        PingFrame::Pong { seq, path, rssis } => {
            let Some(i) = (0..path.len() - 1).find(|&i| path[i] == me && path[i + 1] == sender) else {
                return PingAction::Ignore;
            };
            if i == 0 {
                return PingAction::Done;
            }
            let mut rssis = rssis.clone();
            rssis.push(rssi);
            PingAction::Forward { to: path[i - 1], frame: PingFrame::Pong { seq: *seq, path: path.clone(), rssis } }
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
/// The base's beacon `[0x04][unix_s: u32 BE][utc_offset: i8, 15-min
/// units]` — "I'm here" (node_status::BaseLink) and the time for this
/// node's clock. Must match lora-server's encode_beacon.
pub fn parse_beacon(bytes: &[u8]) -> Option<(u32, i8)> {
    match bytes {
        [0x04, a, b, c, d, offset] => Some((u32::from_be_bytes([*a, *b, *c, *d]), *offset as i8)),
        _ => None,
    }
}

/// What setting the SI master's clock came to — matches lora-server's
/// `SiClockResult`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SiClockResult {
    /// Set and verified; the master's remaining offset (s).
    Ok(i32),
    NotSynced,
    NoMaster,
    Failed,
}

/// `SICLOCK <origin> ok <offset_s>` / `notsynced` / `nomaster` / `failed`.
pub fn encode_si_clock_report(origin: u16, result: &SiClockResult) -> String {
    match result {
        SiClockResult::Ok(o) => std::format!("SICLOCK {} ok {}", origin, o),
        SiClockResult::NotSynced => std::format!("SICLOCK {} notsynced", origin),
        SiClockResult::NoMaster => std::format!("SICLOCK {} nomaster", origin),
        SiClockResult::Failed => std::format!("SICLOCK {} failed", origin),
    }
}

/// How a firmware update is going — sent to the base as `OTA <origin>
/// <state> [detail]`, matching lora-server's `Frame::Ota`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OtaProgress {
    Checking,
    /// Nothing newer on the server; carries the server's version.
    UpToDate(String),
    /// Writing this version into the spare slot.
    Downloading(String),
    /// Gave up: `disabled`, `busy`, `wifi`, `server`, `download`, `verify`
    /// or `timeout`. The node keeps its current firmware.
    Failed(&'static str),
}

pub fn encode_ota_report(origin: u16, progress: &OtaProgress) -> String {
    match progress {
        OtaProgress::Checking => std::format!("OTA {} checking", origin),
        OtaProgress::UpToDate(v) => std::format!("OTA {} uptodate {}", origin, v),
        OtaProgress::Downloading(v) => std::format!("OTA {} downloading {}", origin, v),
        OtaProgress::Failed(r) => std::format!("OTA {} failed {}", origin, r),
    }
}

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
    fn beacon_parse() {
        // Same bytes as lora-server's beacon_binary_roundtrip.
        assert_eq!(parse_beacon(&[0x04, 0x69, 0x37, 0x1C, 0x75, 0x04]), Some((1_765_219_445, 4)));
        assert_eq!(parse_beacon(&[0x04, 0, 0, 0, 0, 0xEC]), Some((0, -20)));
        assert_eq!(parse_beacon(&[0x04, 0x69, 0x37, 0x1C, 0x75]), None);
        assert_eq!(parse_beacon(&[0x03, 0x69, 0x37, 0x1C, 0x75, 0x04]), None);
        assert_eq!(parse_beacon(b"BEACON 1"), None, "the text beacon is gone");
    }

    #[test]
    fn siclock_setting_and_reports() {
        assert_eq!(Setting::parse("siclock=1"), Some(Setting::SetSiClock));
        assert_eq!(Setting::SetSiClock.encode(), "siclock=1");
        assert_eq!(Setting::parse("siclock=0"), None);
        assert_eq!(encode_si_clock_report(10, &SiClockResult::Ok(-3)), "SICLOCK 10 ok -3");
        assert_eq!(encode_si_clock_report(10, &SiClockResult::NotSynced), "SICLOCK 10 notsynced");
        assert_eq!(encode_si_clock_report(10, &SiClockResult::NoMaster), "SICLOCK 10 nomaster");
        assert_eq!(encode_si_clock_report(10, &SiClockResult::Failed), "SICLOCK 10 failed");
    }

    #[test]
    fn update_setting_roundtrip() {
        assert_eq!(Setting::parse("update=1"), Some(Setting::Update { force: false }));
        assert_eq!(Setting::parse("update=force"), Some(Setting::Update { force: true }));
        assert_eq!(Setting::Update { force: false }.encode(), "update=1");
        assert_eq!(Setting::Update { force: true }.encode(), "update=force");
        assert_eq!(Setting::parse("update=0"), None);
    }

    #[test]
    fn ota_reports_match_lora_server() {
        assert_eq!(encode_ota_report(10, &OtaProgress::Checking), "OTA 10 checking");
        assert_eq!(encode_ota_report(10, &OtaProgress::UpToDate("0.4.0+a1b2c3d4".into())), "OTA 10 uptodate 0.4.0+a1b2c3d4");
        assert_eq!(encode_ota_report(10, &OtaProgress::Downloading("0.4.1+deadbeef.dirty".into())), "OTA 10 downloading 0.4.1+deadbeef.dirty");
        assert_eq!(encode_ota_report(10, &OtaProgress::Failed("wifi")), "OTA 10 failed wifi");
    }

    #[test]
    fn heartbeat_bytes_match_lora_server() {
        // 5 base bytes, then fields [type<<4 | len][value]: chip 0x11, battery
        // 0x21 — the same bytes lora-server's parse_heartbeat tests expect.
        assert_eq!(
            encode_heartbeat(Some((82, 3950)), Some(true), Some(41), Some(-5), None),
            vec![0x03, 0x07, 82, 0x0F, 0x6E, 0x11, 41, 0x21, 0xFB]
        );
        assert_eq!(encode_heartbeat(None, None, None, Some(-5), None), vec![0x03, 0x00, 0, 0, 0, 0x21, 0xFB]);
        assert_eq!(encode_heartbeat(None, Some(false), None, None, None), vec![0x03, 0x02, 0, 0, 0]);
        // Field 3 = SI clock offset, i16 BE — lora-server's heartbeat_field3_si_offset reads -200.
        assert_eq!(encode_heartbeat(None, Some(true), None, None, Some(-200)), vec![0x03, 0x06, 0, 0, 0, 0x32, 0xFF, 0x38]);
    }

    #[test]
    fn config_and_status_queries_parse() {
        assert_eq!(parse_config_query("CFGQUERY 10"), Some(10));
        assert_eq!(parse_config_query("CFGQUERY x"), None);
        assert_eq!(parse_status_query("STATQUERY 10"), Some(10));
        assert_eq!(parse_status_query("VQUERY 10"), None);
    }

    #[test]
    fn config_report_matches_lora_server_wire() {
        let fields = [
            ("addr", 10u64), ("dest", 1), ("freq_hz", 433_920_000), ("sf", 11), ("bw_hz", 125_000),
            ("cr", 5), ("sync_word", 18), ("tx_power_dbm", 10), ("hb_interval", 60),
        ];
        assert_eq!(
            encode_config_report(10, &fields),
            "CFG 10 addr=10 dest=1 freq_hz=433920000 sf=11 bw_hz=125000 cr=5 sync_word=18 tx_power_dbm=10 hb_interval=60"
        );
    }

    #[test]
    fn status_report_matches_lora_server_wire() {
        assert_eq!(encode_status_report(10, Some((83, 3990)), Some(true), 2, 11520), "STAT 10 bat=83/3990 si=1 queue=2 uptime=11520");
        assert_eq!(encode_status_report(10, None, None, 0, 5), "STAT 10 bat=- si=- queue=0 uptime=5");
    }

    #[test]
    fn reboot_setting_roundtrip() {
        assert_eq!(Setting::parse("reboot=1"), Some(Setting::Reboot));
        assert_eq!(Setting::Reboot.encode(), "reboot=1");
        assert_eq!(Setting::parse("reboot=0"), None);
    }

    #[test]
    fn ping_frames_roundtrip_like_lora_server() {
        let f = PingFrame::parse("PING 7 1,10,12 -72").unwrap();
        assert_eq!(f, PingFrame::Ping { seq: 7, path: vec![1, 10, 12], rssis: vec![Some(-72)] });
        assert_eq!(f.encode(), "PING 7 1,10,12 -72");
        assert_eq!(PingFrame::Ping { seq: 7, path: vec![1, 10], rssis: vec![] }.encode(), "PING 7 1,10 -");
        let pong = PingFrame::parse("PONG 7 1,10,12 -72,?,-101").unwrap();
        assert_eq!(pong.encode(), "PONG 7 1,10,12 -72,?,-101");
        assert_eq!(PingFrame::parse("PING 1 1,2,3,4,5,6 -"), None);
        assert_eq!(PingFrame::parse("PING 1 1,1,2 -"), None);
        assert_eq!(PingFrame::parse("HB"), None);
    }

    #[test]
    fn ping_action_rules_like_lora_server() {
        let ping = |rssis: Vec<Option<i16>>| PingFrame::Ping { seq: 7, path: vec![1, 10, 12], rssis };
        let pong = |rssis: Vec<Option<i16>>| PingFrame::Pong { seq: 7, path: vec![1, 10, 12], rssis };
        assert_eq!(ping_action(&ping(vec![]), 10, 1, Some(-72)), PingAction::Forward { to: 12, frame: ping(vec![Some(-72)]) });
        assert_eq!(
            ping_action(&ping(vec![Some(-72)]), 12, 10, Some(-104)),
            PingAction::Answer { to: 10, frame: pong(vec![Some(-72), Some(-104)]) }
        );
        assert_eq!(
            ping_action(&pong(vec![Some(-72), Some(-104)]), 10, 12, None),
            PingAction::Forward { to: 1, frame: pong(vec![Some(-72), Some(-104), None]) }
        );
        assert_eq!(ping_action(&ping(vec![]), 11, 1, Some(-80)), PingAction::Ignore);
        assert_eq!(ping_action(&ping(vec![Some(-72)]), 12, 1, Some(-80)), PingAction::Ignore);
    }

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
