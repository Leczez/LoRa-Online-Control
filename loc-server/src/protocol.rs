// lora-server/src/protocol.rs
//
// Wire format for the control-plane frames layered on top of the existing
// binary PUNCH/HB payloads (see sportident.rs and backend.rs) and the
// binary PunchAck below: a downlink `CMD` frame lets the base station
// change a setting on a specific node, and an uplink `ACK` frame confirms
// it landed.
//
// Two tiers of `Setting`, gated on the *receiving* node's end (see
// esp32-node/src/main.rs), not here:
//
// - `HeartbeatIntervalSecs`/`TxPowerDbm` apply immediately, any time — a
//   bad value here can't strand a node (see the protocol doc's "Command
//   Packets" section).
// - `SettingsMode`/`Addr`/`Dest`/`FreqHz`/`SyncWord`/`Sf`/`BwHz`/`Cr` only
//   apply while the target node is in settings mode (entered/exited via
//   `SettingsMode`, itself just another `Setting`) — these can affect
//   reachability itself, so a node stages them into a pending copy rather
//   than applying live, and only commits (save + reboot) on exit. The
//   reboot's own post-boot ack-verification window (see "RF Parameters" in
//   the protocol doc) is what makes this safe: a bad value self-reverts
//   after one 30-second boot instead of stranding the node the way it
//   would have before that mechanism existed.
//
// `Frame` itself stays plain ASCII text — every variant here is sent at
// most a handful of times per node per session (a boot announcement, an
// occasional settings change), so the airtime cost of decimal-text framing
// is negligible in aggregate, and staying human-readable in lora-tui's raw
// traffic log or a serial console is worth more than the few bytes binary
// framing would save. `encode_punch_ack`/`parse_punch_ack` below are the
// one exception — `PunchAck` used to be a `Frame` variant too, but it's
// sent once per punch, so it moved to packed binary alongside PUNCH/HB (see
// docs/protocols/lora_online_control_protocol.md, "Wire Format").

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setting {
    HeartbeatIntervalSecs(u32),
    /// 2-20 dBm — see sx127x::Config::tx_power_dbm's own doc comment for the
    /// PA_BOOST range this clamps into. Applies immediately; can't strand a
    /// node (worst case is a weaker/stronger signal, not a lost link).
    TxPowerDbm(i8),
    /// Downlink only in practice (a node has no reason to ever send this
    /// uplink) — enters (`true`) or exits (`false`) settings mode on the
    /// target. See this module's doc comment above and
    /// esp32-node/src/main.rs for what that actually does.
    SettingsMode(bool),
    /// Settings-mode-gated — see this module's doc comment.
    Addr(u16),
    Dest(u16),
    FreqHz(u32),
    SyncWord(u8),
    Sf(u8),
    BwHz(u32),
    Cr(u8),
    /// Asks the target node to send a synthetic one-punch card readout
    /// (`card_id` at `station`, `time_s` seconds since local midnight)
    /// through its normal PUNCH path, so an operator can prove a control
    /// works end to end. Applies immediately, any time — it can't strand a
    /// node. The node ignores an identical repeat (the commander resends
    /// until acked), re-acking it. Wire: `testpunch=<card>/<station>/<time_s>`.
    TestPunch { card_id: u32, station: u8, time_s: u32 },
    /// Restart the node. It acks first, then restarts; the commander also
    /// treats the node's boot `VERSION` announcement as the ack, so a lost
    /// ack can't trigger a second reboot. Wire: `reboot=1`.
    Reboot,
    /// Fetch newer firmware over Wi-Fi from lora-server and install it
    /// (`force`: also when not newer). Applies immediately: the node acks,
    /// then updates in the background, reporting `OTA` frames; its boot
    /// `VERSION` confirms success. Wire: `update=1` / `update=force`. See
    /// docs/superpowers/specs/2026-12-05-ota-updates-design.md.
    Update { force: bool },
    /// Set the node's SI master clock from the node's (beacon-synced) clock;
    /// the node acks, then reports `SICLOCK`. Wire: `siclock=1`.
    SetSiClock,
}

impl Setting {
    pub fn encode(&self) -> String {
        match self {
            Setting::HeartbeatIntervalSecs(v) => format!("hb_interval={}", v),
            Setting::TxPowerDbm(v) => format!("tx_power_dbm={}", v),
            Setting::SettingsMode(v) => format!("settings_mode={}", if *v { 1 } else { 0 }),
            Setting::Addr(v) => format!("addr={}", v),
            Setting::Dest(v) => format!("dest={}", v),
            Setting::FreqHz(v) => format!("freq_hz={}", v),
            Setting::SyncWord(v) => format!("sync_word={}", v),
            Setting::Sf(v) => format!("sf={}", v),
            Setting::BwHz(v) => format!("bw_hz={}", v),
            Setting::Cr(v) => format!("cr={}", v),
            Setting::TestPunch { card_id, station, time_s } => format!("testpunch={}/{}/{}", card_id, station, time_s),
            Setting::Reboot => "reboot=1".to_string(),
            Setting::Update { force } => format!("update={}", if *force { "force" } else { "1" }),
            Setting::SetSiClock => "siclock=1".to_string(),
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

// No `Copy` — VersionReport's version field is a String, unlike every other
// variant here, which were all plain integers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// Downlink: `commander` -> node at `target`, asking it to change
    /// `setting`. `commander` travels in the payload (not just inferred from
    /// the radio header) so that once this is relayed, the resulting `Ack`
    /// can be forwarded back to the right place rather than just to
    /// whichever relay last touched it.
    Command { target: u16, commander: u16, setting: Setting },
    /// Uplink: node at `origin` confirming it applied `setting`, addressed
    /// back to `commander` (echoed from the `Command` that prompted it) so
    /// a relay forwarding this ack knows where it's ultimately headed.
    Ack { origin: u16, commander: u16, setting: Setting },
    /// Downlink: asks node `target` to report its firmware version.
    /// Distinct from `Command`/`Ack` (which apply a `Setting` the commander
    /// already knows the value of) since a version's value is exactly what
    /// the commander doesn't have — nothing to echo back and confirm, just
    /// something to report. No `commander`/relay-routing field, same
    /// accepted limitation as `HB` (see its own doc comment): this is a
    /// one-off diagnostic query, not safety-critical config, so relay
    /// support isn't worth the complexity yet.
    VersionQuery { target: u16 },
    /// Uplink: node `origin`'s firmware version. Sent both in reply to a
    /// `VersionQuery` and once, unprompted, right after booting (see
    /// esp32-node/src/main.rs) — same wire shape either way, so parsing
    /// doesn't need to care which prompted it.
    VersionReport { origin: u16, version: String },
    /// Downlink: sent to `target` for every `VersionReport` this base
    /// station receives from it, whether that report was prompted by a
    /// `VersionQuery` or was the node's own unprompted boot announcement —
    /// doesn't distinguish which, since both cases are equally valid proof
    /// the node's current LoRa mode (freq/SF/BW/CR/sync word) is actually
    /// reaching this base station. A freshly booted node uses this as its
    /// "my current config was heard" signal during a short post-boot
    /// window, reverting to a known-good default if none arrives — see
    /// esp32-node/src/main.rs and docs/protocols/lora_online_control_protocol.md,
    /// "RF Parameters". No `commander`/relay-routing field — same accepted
    /// limitation as `VersionReport`/`HB`, not relayed.
    ConfigAck { target: u16 },
    /// Downlink: asks node `target` for its live settings.
    ConfigQuery { target: u16 },
    /// Uplink: node `origin`'s live settings as `key=value` pairs, in wire
    /// order. Parsing requires every key in `CONFIG_KEYS`.
    ConfigReport { origin: u16, fields: Vec<(String, String)> },
    /// Downlink: asks node `target` how it's doing right now.
    StatusQuery { target: u16 },
    /// Uplink: battery (pct, mV) and SI master as in a heartbeat (None = not
    /// known), punches still held, seconds since boot.
    StatusReport { origin: u16, battery: Option<(u8, u16)>, si_present: Option<bool>, queue: u32, uptime_s: u64 },
    /// A ping travelling along `path` (originator first), collecting the
    /// RSSI each hop received it at (None = the radio gave no reading).
    /// See `ping_action`.
    Ping { seq: u16, path: Vec<u16>, rssis: Vec<Option<i16>> },
    /// The answer, travelling `path` backwards, still collecting RSSIs.
    Pong { seq: u16, path: Vec<u16>, rssis: Vec<Option<i16>> },
    /// Uplink: how a firmware update (`Setting::Update`) is going on node
    /// `origin`. Wire: `OTA <origin> <state> [detail]`.
    Ota { origin: u16, progress: OtaProgress },
    /// Uplink: the result of `siclock=1`: `SICLOCK <origin> ok <offset_s>`
    /// (the master's offset after setting) or `notsynced|nomaster|failed`.
    SiClockReport { origin: u16, result: SiClockResult },
}

/// What a node reports after being told to set its SI master's clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SiClockResult {
    /// Set and verified; the master's remaining offset in seconds.
    Ok(i32),
    /// The node hasn't synced its own clock from a beacon yet.
    NotSynced,
    /// No SI master connected.
    NoMaster,
    /// The master didn't take the time (or didn't answer).
    Failed,
}

/// Progress of a node's firmware update, as carried by `Frame::Ota`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OtaProgress {
    /// Wi-Fi joined, asking lora-server for its version.
    Checking,
    /// Nothing newer; carries the server's version.
    UpToDate(String),
    /// Writing this version into the spare slot.
    Downloading(String),
    /// Gave up (one of `OTA_FAIL_REASONS`); the node keeps its firmware.
    Failed(String),
}

/// Reasons a node may give in `OTA <origin> failed <reason>`.
pub const OTA_FAIL_REASONS: [&str; 7] = ["disabled", "busy", "wifi", "server", "download", "verify", "timeout"];

/// Keys a `CFG` report must carry.
pub const CONFIG_KEYS: [&str; 9] =
    ["addr", "dest", "freq_hz", "sf", "bw_hz", "cr", "sync_word", "tx_power_dbm", "hb_interval"];

/// Longest ping path: originator plus up to 4 hops.
pub const MAX_PING_PATH: usize = 5;

fn encode_path(path: &[u16]) -> String {
    path.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(",")
}

fn encode_rssis(rssis: &[Option<i16>]) -> String {
    if rssis.is_empty() {
        return "-".to_string();
    }
    rssis.iter().map(|r| r.map_or("?".to_string(), |v| v.to_string())).collect::<Vec<_>>().join(",")
}

fn parse_path(s: &str) -> Option<Vec<u16>> {
    let path: Vec<u16> = s.split(',').map(|a| a.parse().ok()).collect::<Option<_>>()?;
    let ok_len = (2..=MAX_PING_PATH).contains(&path.len());
    (ok_len && path.windows(2).all(|w| w[0] != w[1])).then_some(path)
}

fn parse_rssis(s: &str, path_len: usize) -> Option<Vec<Option<i16>>> {
    if s == "-" {
        return Some(Vec::new());
    }
    let rssis: Vec<Option<i16>> = s
        .split(',')
        .map(|r| if r == "?" { Some(None) } else { r.parse().ok().map(Some) })
        .collect::<Option<_>>()?;
    // At most one reading per hop, there and back.
    (rssis.len() <= 2 * (path_len - 1)).then_some(rssis)
}

fn parse_ping_parts(rest: &str) -> Option<(u16, Vec<u16>, Vec<Option<i16>>)> {
    let mut parts = rest.split(' ');
    let seq = parts.next()?.parse().ok()?;
    let path = parse_path(parts.next()?)?;
    let rssis = parse_rssis(parts.next()?, path.len())?;
    parts.next().is_none().then_some((seq, path, rssis))
}

/// What a station does with a received `PING`/`PONG`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PingAction {
    /// Not for this station (overheard, or from the wrong neighbour).
    Ignore,
    /// Pass it on, with this station's RSSI appended.
    Forward { to: u16, frame: Frame },
    /// This station is the target: answer with a `PONG` back along the path.
    Answer { to: u16, frame: Frame },
    /// The `PONG` is back at its originator: the finished result.
    Done { seq: u16, path: Vec<u16>, rssis: Vec<Option<i16>> },
}

/// Applies the ping rules for station `me`, which received `frame` from
/// radio sender `sender` at `rssi`. A station acts on a `PING` only where it
/// appears in the path right after the sender, and on a `PONG` only where it
/// appears right before the sender — everything overheard is ignored, so a
/// ping can't multiply.
pub fn ping_action(frame: &Frame, me: u16, sender: u16, rssi: Option<i16>) -> PingAction {
    match frame {
        Frame::Ping { seq, path, rssis } => {
            let Some(i) = (1..path.len()).find(|&i| path[i] == me && path[i - 1] == sender) else {
                return PingAction::Ignore;
            };
            let mut rssis = rssis.clone();
            rssis.push(rssi);
            if i == path.len() - 1 {
                PingAction::Answer { to: path[i - 1], frame: Frame::Pong { seq: *seq, path: path.clone(), rssis } }
            } else {
                PingAction::Forward { to: path[i + 1], frame: Frame::Ping { seq: *seq, path: path.clone(), rssis } }
            }
        }
        Frame::Pong { seq, path, rssis } => {
            let Some(i) = (0..path.len() - 1).find(|&i| path[i] == me && path[i + 1] == sender) else {
                return PingAction::Ignore;
            };
            let mut rssis = rssis.clone();
            rssis.push(rssi);
            if i == 0 {
                PingAction::Done { seq: *seq, path: path.clone(), rssis }
            } else {
                PingAction::Forward { to: path[i - 1], frame: Frame::Pong { seq: *seq, path: path.clone(), rssis } }
            }
        }
        _ => PingAction::Ignore,
    }
}

impl Frame {
    pub fn encode(&self) -> String {
        match self {
            Frame::Command { target, commander, setting } => format!("CMD {} {} {}", target, commander, setting.encode()),
            Frame::Ack { origin, commander, setting } => format!("ACK {} {} {}", origin, commander, setting.encode()),
            Frame::VersionQuery { target } => format!("VQUERY {}", target),
            Frame::VersionReport { origin, version } => format!("VERSION {} {}", origin, version),
            Frame::ConfigAck { target } => format!("CACK {}", target),
            Frame::ConfigQuery { target } => format!("CFGQUERY {}", target),
            Frame::ConfigReport { origin, fields } => {
                let kv: Vec<String> = fields.iter().map(|(k, v)| format!("{k}={v}")).collect();
                format!("CFG {} {}", origin, kv.join(" "))
            }
            Frame::StatusQuery { target } => format!("STATQUERY {}", target),
            Frame::StatusReport { origin, battery, si_present, queue, uptime_s } => format!(
                "STAT {} bat={} si={} queue={} uptime={}",
                origin,
                battery.map_or("-".to_string(), |(p, mv)| format!("{p}/{mv}")),
                si_present.map_or("-", |s| if s { "1" } else { "0" }),
                queue,
                uptime_s
            ),
            Frame::Ping { seq, path, rssis } => format!("PING {} {} {}", seq, encode_path(path), encode_rssis(rssis)),
            Frame::Pong { seq, path, rssis } => format!("PONG {} {} {}", seq, encode_path(path), encode_rssis(rssis)),
            Frame::SiClockReport { origin, result } => match result {
                SiClockResult::Ok(offset) => format!("SICLOCK {} ok {}", origin, offset),
                SiClockResult::NotSynced => format!("SICLOCK {} notsynced", origin),
                SiClockResult::NoMaster => format!("SICLOCK {} nomaster", origin),
                SiClockResult::Failed => format!("SICLOCK {} failed", origin),
            },
            Frame::Ota { origin, progress } => match progress {
                OtaProgress::Checking => format!("OTA {} checking", origin),
                OtaProgress::UpToDate(v) => format!("OTA {} uptodate {}", origin, v),
                OtaProgress::Downloading(v) => format!("OTA {} downloading {}", origin, v),
                OtaProgress::Failed(r) => format!("OTA {} failed {}", origin, r),
            },
        }
    }

    pub fn parse(s: &str) -> Option<Frame> {
        if let Some(rest) = s.strip_prefix("CMD ") {
            let mut parts = rest.splitn(3, ' ');
            let target: u16 = parts.next()?.parse().ok()?;
            let commander: u16 = parts.next()?.parse().ok()?;
            let setting = Setting::parse(parts.next()?)?;
            return Some(Frame::Command { target, commander, setting });
        }
        if let Some(rest) = s.strip_prefix("ACK ") {
            let mut parts = rest.splitn(3, ' ');
            let origin: u16 = parts.next()?.parse().ok()?;
            let commander: u16 = parts.next()?.parse().ok()?;
            let setting = Setting::parse(parts.next()?)?;
            return Some(Frame::Ack { origin, commander, setting });
        }
        if let Some(rest) = s.strip_prefix("VQUERY ") {
            let target: u16 = rest.trim().parse().ok()?;
            return Some(Frame::VersionQuery { target });
        }
        if let Some(rest) = s.strip_prefix("VERSION ") {
            let mut parts = rest.splitn(2, ' ');
            let origin: u16 = parts.next()?.parse().ok()?;
            let version = parts.next()?.to_string();
            if version.is_empty() {
                return None;
            }
            return Some(Frame::VersionReport { origin, version });
        }
        if let Some(rest) = s.strip_prefix("CFGQUERY ") {
            return Some(Frame::ConfigQuery { target: rest.trim().parse().ok()? });
        }
        if let Some(rest) = s.strip_prefix("STATQUERY ") {
            return Some(Frame::StatusQuery { target: rest.trim().parse().ok()? });
        }
        if let Some(rest) = s.strip_prefix("CFG ") {
            let mut parts = rest.split(' ');
            let origin: u16 = parts.next()?.parse().ok()?;
            let fields: Vec<(String, String)> = parts
                .map(|kv| {
                    let (k, v) = kv.split_once('=')?;
                    v.parse::<i64>().ok()?;
                    Some((k.to_string(), v.to_string()))
                })
                .collect::<Option<_>>()?;
            let complete = CONFIG_KEYS.iter().all(|k| fields.iter().any(|(fk, _)| fk == k));
            return complete.then_some(Frame::ConfigReport { origin, fields });
        }
        if let Some(rest) = s.strip_prefix("STAT ") {
            let mut parts = rest.split(' ');
            let origin: u16 = parts.next()?.parse().ok()?;
            let bat = parts.next()?.strip_prefix("bat=")?;
            let battery = if bat == "-" {
                None
            } else {
                let (p, mv) = bat.split_once('/')?;
                Some((p.parse().ok()?, mv.parse().ok()?))
            };
            let si_present = match parts.next()?.strip_prefix("si=")? {
                "1" => Some(true),
                "0" => Some(false),
                "-" => None,
                _ => return None,
            };
            let queue = parts.next()?.strip_prefix("queue=")?.parse().ok()?;
            let uptime_s = parts.next()?.strip_prefix("uptime=")?.parse().ok()?;
            if parts.next().is_some() {
                return None;
            }
            return Some(Frame::StatusReport { origin, battery, si_present, queue, uptime_s });
        }
        if let Some(rest) = s.strip_prefix("PING ") {
            let (seq, path, rssis) = parse_ping_parts(rest)?;
            return Some(Frame::Ping { seq, path, rssis });
        }
        if let Some(rest) = s.strip_prefix("PONG ") {
            let (seq, path, rssis) = parse_ping_parts(rest)?;
            return Some(Frame::Pong { seq, path, rssis });
        }
        if let Some(rest) = s.strip_prefix("SICLOCK ") {
            let words: Vec<&str> = rest.split(' ').collect();
            let origin: u16 = words.first()?.parse().ok()?;
            let result = match words[1..] {
                ["ok", offset] => SiClockResult::Ok(offset.parse().ok()?),
                ["notsynced"] => SiClockResult::NotSynced,
                ["nomaster"] => SiClockResult::NoMaster,
                ["failed"] => SiClockResult::Failed,
                _ => return None,
            };
            return Some(Frame::SiClockReport { origin, result });
        }
        if let Some(rest) = s.strip_prefix("OTA ") {
            let words: Vec<&str> = rest.split(' ').collect();
            let origin: u16 = words.first()?.parse().ok()?;
            let progress = match words[1..] {
                ["checking"] => OtaProgress::Checking,
                ["uptodate", v] if !v.is_empty() => OtaProgress::UpToDate(v.to_string()),
                ["downloading", v] if !v.is_empty() => OtaProgress::Downloading(v.to_string()),
                ["failed", r] if OTA_FAIL_REASONS.contains(&r) => OtaProgress::Failed(r.to_string()),
                _ => return None,
            };
            return Some(Frame::Ota { origin, progress });
        }
        if let Some(rest) = s.strip_prefix("CACK ") {
            let target: u16 = rest.trim().parse().ok()?;
            return Some(Frame::ConfigAck { target });
        }
        None
    }
}

// Wire tag byte for the binary beacon — next to PUNCH 0x01, PACK 0x02, HB 0x03.
pub const TAG_BEACON: u8 = 0x04;

/// The base station's beacon: `[0x04][unix_s: u32 BE][utc_offset: i8 in
/// 15-minute units]`. Nodes count it as hearing the base and set their clock
/// from it (docs/superpowers/specs/2026-12-08-si-master-clock-sync-design.md).
/// Binary so it takes no longer on air than the old text `BEACON <origin>`.
pub fn encode_beacon(unix_s: u32, utc_offset_quarters: i8) -> Vec<u8> {
    let mut b = vec![TAG_BEACON];
    b.extend_from_slice(&unix_s.to_be_bytes());
    b.push(utc_offset_quarters as u8);
    b
}

pub fn parse_beacon(bytes: &[u8]) -> Option<(u32, i8)> {
    match bytes {
        [TAG_BEACON, a, b, c, d, offset] => Some((u32::from_be_bytes([*a, *b, *c, *d]), *offset as i8)),
        _ => None,
    }
}

// Wire tag byte for the binary PunchAck frame — see sportident.rs's
// TAG_PUNCH doc comment for the full tag registry.
const TAG_PUNCH_ACK: u8 = 0x02;
// tag + node(2) + card_id(4), always this exact length.
const PUNCH_ACK_LEN: usize = 7;

/// Confirms to `node` that its punch for `card_id` was received. A node
/// holds its next punch (stop-and-wait, see the protocol doc) until this
/// arrives or a retry timeout elapses, so only one punch is ever
/// unacknowledged at a time per node — `card_id` alone is enough to
/// disambiguate since there's never more than one outstanding. Binary, not
/// part of the `Frame` enum above — see this module's doc comment for why:
/// sent once per punch, same traffic volume as PUNCH itself.
///
/// Wire format: `[tag:1][node:u16][card_id:u32]`, big-endian.
pub fn encode_punch_ack(node: u16, card_id: u32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(PUNCH_ACK_LEN);
    buf.push(TAG_PUNCH_ACK);
    buf.extend_from_slice(&node.to_be_bytes());
    buf.extend_from_slice(&card_id.to_be_bytes());
    buf
}

/// Inverse of `encode_punch_ack`.
pub fn parse_punch_ack(bytes: &[u8]) -> Option<(u16, u32)> {
    if bytes.len() != PUNCH_ACK_LEN || bytes[0] != TAG_PUNCH_ACK {
        return None;
    }
    let node = u16::from_be_bytes([bytes[1], bytes[2]]);
    let card_id = u32::from_be_bytes([bytes[3], bytes[4], bytes[5], bytes[6]]);
    Some((node, card_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CFG_WIRE: &str = "CFG 10 addr=10 dest=1 freq_hz=433920000 sf=11 bw_hz=125000 cr=5 sync_word=18 tx_power_dbm=10 hb_interval=60";

    #[test]
    fn cfgquery_and_cfg_roundtrip() {
        assert_eq!(Frame::parse("CFGQUERY 10"), Some(Frame::ConfigQuery { target: 10 }));
        assert_eq!(Frame::ConfigQuery { target: 10 }.encode(), "CFGQUERY 10");
        let f = Frame::parse(CFG_WIRE).unwrap();
        match &f {
            Frame::ConfigReport { origin, fields } => {
                assert_eq!(*origin, 10);
                assert_eq!(fields.len(), 9);
                assert_eq!(fields[0], ("addr".to_string(), "10".to_string()));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(f.encode(), CFG_WIRE);
    }

    #[test]
    fn stat_roundtrip_with_and_without_battery() {
        let full = "STAT 10 bat=83/3990 si=1 queue=2 uptime=11520";
        let f = Frame::parse(full).unwrap();
        assert_eq!(
            f,
            Frame::StatusReport { origin: 10, battery: Some((83, 3990)), si_present: Some(true), queue: 2, uptime_s: 11520 }
        );
        assert_eq!(f.encode(), full);
        let bare = "STAT 10 bat=- si=- queue=0 uptime=5";
        let f = Frame::parse(bare).unwrap();
        assert_eq!(f, Frame::StatusReport { origin: 10, battery: None, si_present: None, queue: 0, uptime_s: 5 });
        assert_eq!(f.encode(), bare);
        assert_eq!(Frame::parse("STATQUERY 10"), Some(Frame::StatusQuery { target: 10 }));
        assert_eq!(Frame::StatusQuery { target: 10 }.encode(), "STATQUERY 10");
    }

    #[test]
    fn cfg_and_stat_reject_truncated() {
        assert_eq!(Frame::parse("CFG 10 addr=10 dest=1 freq_hz=433920000 sf=11 bw_hz=125000 cr=5 sync_word=18 tx_power_dbm=10"), None);
        assert_eq!(Frame::parse("CFG 10 addr=10 dest=1 freq_hz=4339"), None);
        assert_eq!(Frame::parse("STAT 10 bat=83/3990 si=1 queue=2"), None);
        assert_eq!(Frame::parse("STAT 10 bat=83 si=1 queue=2 uptime=1"), None);
        assert_eq!(Frame::parse("STAT x bat=- si=- queue=0 uptime=5"), None);
    }

    #[test]
    fn ping_pong_roundtrip() {
        let f = Frame::parse("PING 7 1,10,12 -72").unwrap();
        assert_eq!(f, Frame::Ping { seq: 7, path: vec![1, 10, 12], rssis: vec![Some(-72)] });
        assert_eq!(f.encode(), "PING 7 1,10,12 -72");
        let empty = Frame::Ping { seq: 7, path: vec![1, 10], rssis: vec![] };
        assert_eq!(empty.encode(), "PING 7 1,10 -");
        assert_eq!(Frame::parse("PING 7 1,10 -"), Some(empty));
        let pong = Frame::parse("PONG 7 1,10,12 -72,?,-101").unwrap();
        assert_eq!(pong, Frame::Pong { seq: 7, path: vec![1, 10, 12], rssis: vec![Some(-72), None, Some(-101)] });
        assert_eq!(pong.encode(), "PONG 7 1,10,12 -72,?,-101");
    }

    #[test]
    fn ping_path_limits() {
        assert_eq!(Frame::parse("PING 1 10 -"), None);
        assert_eq!(Frame::parse("PING 1 1,2,3,4,5,6 -"), None);
        assert!(Frame::parse("PING 1 1,2,3,4,5 -").is_some());
        assert_eq!(Frame::parse("PING 1 1,1,2 -"), None);
        assert_eq!(Frame::parse("PING 1 1,x -"), None);
    }

    #[test]
    fn beacon_binary_roundtrip() {
        let b = encode_beacon(1_765_219_445, 4);
        assert_eq!(b, [0x04, 0x69, 0x37, 0x1C, 0x75, 0x04]);
        assert_eq!(parse_beacon(&b), Some((1_765_219_445, 4)));
        assert_eq!(parse_beacon(&encode_beacon(0, -20)), Some((0, -20)));
        assert_eq!(parse_beacon(&b[..5]), None);
        assert_eq!(parse_beacon(&[0x03, 0x69, 0x37, 0x1C, 0x75, 0x04]), None);
    }

    #[test]
    fn binary_beacon_is_not_a_text_frame() {
        let b = encode_beacon(1_765_219_445, 4);
        assert_eq!(Frame::parse(&String::from_utf8_lossy(&b)), None);
        assert_eq!(Frame::parse("BEACON 1"), None, "the text beacon is gone");
    }

    #[test]
    fn siclock_setting_roundtrip() {
        assert_eq!(Setting::parse("siclock=1"), Some(Setting::SetSiClock));
        assert_eq!(Setting::SetSiClock.encode(), "siclock=1");
        assert_eq!(Setting::parse("siclock=0"), None);
    }

    #[test]
    fn siclock_reports_roundtrip() {
        for (wire, result) in [
            ("SICLOCK 10 ok -3", SiClockResult::Ok(-3)),
            ("SICLOCK 10 notsynced", SiClockResult::NotSynced),
            ("SICLOCK 10 nomaster", SiClockResult::NoMaster),
            ("SICLOCK 10 failed", SiClockResult::Failed),
        ] {
            let f = Frame::SiClockReport { origin: 10, result };
            assert_eq!(Frame::parse(wire), Some(f.clone()), "{wire}");
            assert_eq!(f.encode(), wire);
        }
        for bad in ["SICLOCK 10 ok x", "SICLOCK 10 ok", "SICLOCK 10 dancing", "SICLOCK x failed", "SICLOCK 10 failed now"] {
            assert_eq!(Frame::parse(bad), None, "{bad}");
        }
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
    fn ota_frames_roundtrip() {
        for s in ["OTA 10 checking", "OTA 10 uptodate 0.4.0+a1b2c3d4", "OTA 10 downloading 0.4.1+deadbeef.dirty", "OTA 10 failed wifi"] {
            assert_eq!(Frame::parse(s).unwrap().encode(), s);
        }
        assert_eq!(Frame::parse("OTA 10 failed wifi"), Some(Frame::Ota { origin: 10, progress: OtaProgress::Failed("wifi".into()) }));
    }

    #[test]
    fn malformed_ota_frames_rejected() {
        for s in ["OTA x checking", "OTA 10", "OTA 10 checking extra", "OTA 10 uptodate", "OTA 10 downloading",
                  "OTA 10 failed", "OTA 10 failed meteor", "OTA 10 dancing", "OTA 10 uptodate a b"] {
            assert_eq!(Frame::parse(s), None, "{s}");
        }
    }

    #[test]
    fn reboot_setting_roundtrip() {
        assert_eq!(Setting::parse("reboot=1"), Some(Setting::Reboot));
        assert_eq!(Setting::Reboot.encode(), "reboot=1");
        assert_eq!(Setting::parse("reboot=0"), None);
    }

    fn ping(seq: u16, path: &[u16], rssis: &[Option<i16>]) -> Frame {
        Frame::Ping { seq, path: path.to_vec(), rssis: rssis.to_vec() }
    }

    fn pong(seq: u16, path: &[u16], rssis: &[Option<i16>]) -> Frame {
        Frame::Pong { seq, path: path.to_vec(), rssis: rssis.to_vec() }
    }

    #[test]
    fn ping_action_forwards_and_appends_rssi() {
        assert_eq!(
            ping_action(&ping(7, &[1, 10, 12], &[]), 10, 1, Some(-72)),
            PingAction::Forward { to: 12, frame: ping(7, &[1, 10, 12], &[Some(-72)]) }
        );
    }

    #[test]
    fn ping_action_target_answers() {
        assert_eq!(
            ping_action(&ping(7, &[1, 10, 12], &[Some(-72)]), 12, 10, Some(-104)),
            PingAction::Answer { to: 10, frame: pong(7, &[1, 10, 12], &[Some(-72), Some(-104)]) }
        );
    }

    #[test]
    fn pong_travels_back_and_completes() {
        let at_10 = ping_action(&pong(7, &[1, 10, 12], &[Some(-72), Some(-104)]), 10, 12, Some(-101));
        assert_eq!(at_10, PingAction::Forward { to: 1, frame: pong(7, &[1, 10, 12], &[Some(-72), Some(-104), Some(-101)]) });
        let at_1 = ping_action(&pong(7, &[1, 10, 12], &[Some(-72), Some(-104), Some(-101)]), 1, 10, Some(-70));
        assert_eq!(
            at_1,
            PingAction::Done { seq: 7, path: vec![1, 10, 12], rssis: vec![Some(-72), Some(-104), Some(-101), Some(-70)] }
        );
    }

    #[test]
    fn ping_action_ignores_overheard_and_wrong_sender() {
        assert_eq!(ping_action(&ping(7, &[1, 10, 12], &[]), 11, 1, Some(-80)), PingAction::Ignore);
        assert_eq!(ping_action(&ping(7, &[1, 10, 12], &[Some(-72)]), 12, 1, Some(-80)), PingAction::Ignore);
        assert_eq!(ping_action(&pong(7, &[1, 10, 12], &[Some(-72), Some(-104)]), 12, 10, Some(-80)), PingAction::Ignore);
        // The originator overhearing its own PING forwarded by 10 does nothing.
        assert_eq!(ping_action(&ping(7, &[1, 10, 12], &[Some(-72)]), 1, 10, Some(-70)), PingAction::Ignore);
        // Not a ping at all.
        assert_eq!(ping_action(&Frame::VersionQuery { target: 1 }, 1, 10, None), PingAction::Ignore);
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
        assert_eq!(Setting::parse("testpunch=1/2/3/4"), None);
    }

    #[test]
    fn test_command_frame_with_testpunch() {
        assert_eq!(
            Frame::parse("CMD 10 1 testpunch=511764/31/43200"),
            Some(Frame::Command {
                target: 10,
                commander: 1,
                setting: Setting::TestPunch { card_id: 511764, station: 31, time_s: 43200 },
            })
        );
    }

    #[test]
    fn test_command_round_trips() {
        let frame = Frame::Command { target: 5, commander: 1, setting: Setting::HeartbeatIntervalSecs(30) };
        let encoded = frame.encode();
        assert_eq!(encoded, "CMD 5 1 hb_interval=30");
        assert_eq!(Frame::parse(&encoded), Some(frame));
    }

    #[test]
    fn test_ack_round_trips() {
        let frame = Frame::Ack { origin: 7, commander: 1, setting: Setting::HeartbeatIntervalSecs(45) };
        let encoded = frame.encode();
        assert_eq!(encoded, "ACK 7 1 hb_interval=45");
        assert_eq!(Frame::parse(&encoded), Some(frame));
    }

    #[test]
    fn test_punch_ack_round_trips() {
        let encoded = encode_punch_ack(12, 123456);
        assert_eq!(encoded, vec![TAG_PUNCH_ACK, 0x00, 0x0C, 0x00, 0x01, 0xE2, 0x40]);
        assert_eq!(parse_punch_ack(&encoded), Some((12, 123456)));
    }

    #[test]
    fn test_parse_punch_ack_rejects_wrong_tag_or_length() {
        let mut wrong_tag = encode_punch_ack(12, 123456);
        wrong_tag[0] = 0xFF;
        assert_eq!(parse_punch_ack(&wrong_tag), None);
        assert_eq!(parse_punch_ack(&encode_punch_ack(12, 123456)[..6]), None);
        assert_eq!(parse_punch_ack(&[]), None);
    }

    #[test]
    fn test_parse_rejects_unrelated_text() {
        assert_eq!(Frame::parse("HB"), None);
        assert_eq!(Frame::parse("PUNCH 123 31:36070"), None);
        assert_eq!(Frame::parse(""), None);
    }

    #[test]
    fn test_parse_rejects_malformed_command() {
        assert_eq!(Frame::parse("CMD notanumber 1 hb_interval=30"), None);
        assert_eq!(Frame::parse("CMD 5 notanumber hb_interval=30"), None);
        assert_eq!(Frame::parse("CMD 5 1 unknown_setting=30"), None);
        assert_eq!(Frame::parse("CMD 5 1 hb_interval=notanumber"), None);
        assert_eq!(Frame::parse("CMD 5"), None);
        assert_eq!(Frame::parse("CMD 5 1"), None);
    }

    #[test]
    fn test_settings_mode_gated_settings_round_trip() {
        for setting in [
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
            assert_eq!(Setting::parse(&setting.encode()), Some(setting), "{:?}", setting);
        }
    }

    #[test]
    fn test_settings_mode_encoding_uses_1_and_0() {
        assert_eq!(Setting::SettingsMode(true).encode(), "settings_mode=1");
        assert_eq!(Setting::SettingsMode(false).encode(), "settings_mode=0");
        assert_eq!(Setting::parse("settings_mode=2"), None);
    }

    #[test]
    fn test_command_round_trips_with_settings_mode_gated_setting() {
        let frame = Frame::Command { target: 5, commander: 1, setting: Setting::Sf(11) };
        let encoded = frame.encode();
        assert_eq!(encoded, "CMD 5 1 sf=11");
        assert_eq!(Frame::parse(&encoded), Some(frame));
    }

    #[test]
    fn test_version_query_round_trips() {
        let frame = Frame::VersionQuery { target: 10 };
        let encoded = frame.encode();
        assert_eq!(encoded, "VQUERY 10");
        assert_eq!(Frame::parse(&encoded), Some(frame));
    }

    #[test]
    fn test_version_report_round_trips() {
        let frame = Frame::VersionReport { origin: 10, version: "0.1.0+a1b2c3d4.dirty".to_string() };
        let encoded = frame.encode();
        assert_eq!(encoded, "VERSION 10 0.1.0+a1b2c3d4.dirty");
        assert_eq!(Frame::parse(&encoded), Some(frame));
    }

    #[test]
    fn test_parse_rejects_malformed_version_query() {
        assert_eq!(Frame::parse("VQUERY notanumber"), None);
        assert_eq!(Frame::parse("VQUERY"), None);
    }

    #[test]
    fn test_parse_rejects_malformed_version_report() {
        assert_eq!(Frame::parse("VERSION notanumber 0.1.0"), None);
        assert_eq!(Frame::parse("VERSION 10"), None);
        assert_eq!(Frame::parse("VERSION 10 "), None);
        assert_eq!(Frame::parse("VERSION"), None);
    }

    #[test]
    fn test_config_ack_round_trips() {
        let frame = Frame::ConfigAck { target: 10 };
        let encoded = frame.encode();
        assert_eq!(encoded, "CACK 10");
        assert_eq!(Frame::parse(&encoded), Some(frame));
    }

    #[test]
    fn test_parse_rejects_malformed_config_ack() {
        assert_eq!(Frame::parse("CACK notanumber"), None);
        assert_eq!(Frame::parse("CACK"), None);
    }

    #[test]
    fn core_encodings_match_server() {
        // The gateways send these instead of the server: same bytes on air.
        use crate::sportident::{CardReadout, ControlPunch};
        let punch = CardReadout { card_id: 1234, punches: vec![ControlPunch { station: 31, time_s: 36000 }] }.to_payload(10, 1);
        assert_eq!(loc_gateway_core::frames::punch_ack(&punch), Some(encode_punch_ack(10, 1234)));
        assert_eq!(loc_gateway_core::frames::classify(&punch), loc_gateway_core::frames::Incoming::Punch { origin: 10, dest: 1 });
        assert_eq!(loc_gateway_core::frames::config_ack(10), Frame::ConfigAck { target: 10 }.encode());
        assert_eq!(loc_gateway_core::frames::beacon(1_765_219_445, 4), encode_beacon(1_765_219_445, 4));
    }
}
