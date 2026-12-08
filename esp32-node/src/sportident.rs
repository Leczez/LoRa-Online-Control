//! SportIdent protocol parsing, ported from `lora-server/src/sportident.rs`.
//!
//! This is a direct port of that file's transport-agnostic logic (packet
//! framing, CRC16, card-image/autosend-punch parsing) — not a rewrite. The
//! RPi side reads bytes from a `serialport::SerialPort`; here `SiReader<T>`
//! is generic over any `std::io::Read + std::io::Write` byte source, so the
//! same parsing state machine works unchanged once fed from the CP210x VCP
//! transport in `cp210x.rs` instead. If this proves out on real hardware,
//! the transport-agnostic half of both files is a good candidate for the
//! shared `sportident-proto` crate the original design doc called for —
//! not done yet since duplicating a working, tested parser was lower-risk
//! than extracting a crate around something not yet validated.

use std::io::{Read, Write};
use std::time::Duration;

// ─── USB device identity ───────────────────────────────────────────────────
// SportIdent BSM7/BSM8-USB master stations use a Silicon Labs CP210x
// USB-to-UART bridge internally — this is why cp210x.rs exists at all rather
// than the plain esp-idf usb_host_cdc_acm driver (CP210x isn't a standards-
// compliant CDC-ACM device).
pub const SI_VID: u16 = 0x10C4;
pub const SI_PID: u16 = 0x800A;
pub const SI_BAUD: u32 = 38400;

// ─── Protocol constants ─────────────────────────────────────────────────────

const STX: u8 = 0x02;
const ETX: u8 = 0x03;
const WAKEUP: u8 = 0xFF;

const C_SI5_DET: u8 = 0xE5;
const C_SI6_DET: u8 = 0xE6;
const C_SI9_DET: u8 = 0xE8;
const C_SI_REM: u8 = 0xE7;

const C_GET_SI5: u8 = 0xB1;
const C_GET_SI6: u8 = 0xE1;
const C_GET_SI9: u8 = 0xEF;

const C_TRANS_REC: u8 = 0xD3;

const PUNCH_CARD_OFFSET: usize = 0;
const PUNCH_TIME_OFFSET: usize = 5;
const PUNCH_BACKUP_OFFSET_OFFSET: usize = 8;

const REC_PTD: usize = 0;
const REC_CN: usize = 1;
const REC_PTH: usize = 2;
const REC_PTL: usize = 3;

const SI9_PUNCH_COUNT_OFFSET: usize = 0x16;
const SI9_PUNCH_START_OFFSET: usize = 0x38;
const SI9_PUNCH_MAX: usize = 50;

const SI1011_PUNCH_COUNT_OFFSET: usize = 0x16;
const SI1011_PUNCH_START_OFFSET: usize = 128;
const SI1011_PUNCH_MAX: usize = 64;

const SI6_PUNCH_COUNT_OFFSET: usize = 18;
const SI6_PUNCH_START_OFFSET: usize = 128;
const SI6_PUNCH_MAX: usize = 64;

const SI5_PUNCH_COUNT_OFFSET: usize = 23;
const SI5_PUNCH_START_OFFSET: usize = 32;
const SI5_PUNCH_MAX: usize = 30;
const SI5_REC_LEN: usize = 3;
const SI5_REC_CN: usize = 0;
const SI5_REC_PTH: usize = 1;
const SI5_REC_PTL: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq)]
enum CardSeries { Si6, Si9, Si8, Si10Or11, Other(u8) }

impl CardSeries {
    fn from_byte(b: u8) -> Self {
        match b {
            0x00 => CardSeries::Si6,
            0x01 => CardSeries::Si9,
            0x02 => CardSeries::Si8,
            0x0F => CardSeries::Si10Or11,
            other => CardSeries::Other(other),
        }
    }
}

const C_GET_SYS_VAL: u8 = 0x83;
const O_MODE: u8 = 0x71;
const O_PROTO: u8 = 0x74;
const M_CONTROL: u8 = 0x02;

const C_GET_BACKUP: u8 = 0x81;
// Extended protocol: SET TIME (7 bytes, see si_clock::si_time_bytes) and GET
// TIME (no data); both answer with the station code + the 7 time bytes.
const C_SET_TIME: u8 = 0xF6;
const C_GET_TIME: u8 = 0xF7;
const TIME_LEN: usize = 7;
const TIME_TIMEOUT: Duration = Duration::from_secs(1);
const BACKUP_REC_LEN: u8 = 8;

// ─── Public types ────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct ControlPunch {
    pub station: u8,
    pub time_s: u32,
}

// Wire tag byte for the binary PUNCH frame — must match lora-server's own
// sportident.rs::TAG_PUNCH exactly. Safe against collision with the
// remaining plain-text control frames (VQUERY/VERSION/CACK), which all
// start with an ASCII uppercase letter (0x41+); PACK uses 0x02, HB uses
// 0x03 (see protocol.rs and main.rs respectively).
const TAG_PUNCH: u8 = 0x01;

#[derive(Debug, Clone)]
pub struct CardReadout {
    pub card_id: u32,
    pub punches: Vec<ControlPunch>,
}

impl CardReadout {
    /// Binary wire format sent over LoRa — must match lora-server's own
    /// `CardReadout::to_payload` exactly, since that's what parses it on
    /// receive: `[tag:1][origin:u16][dest:u16][card_id:u32][count:u8]
    /// {[station:u8][time_s:u32]}*count`, all multi-byte integers
    /// big-endian. See docs/protocols/lora_online_control_protocol.md,
    /// "Wire Format", for why this moved off plain text.
    ///
    /// `dest` is the intended final recipient (this node's own configured
    /// `--dest`/config-portal value): LoRa is a broadcast medium, so every
    /// node in range decodes every packet regardless of `dest` —
    /// lora-server relies on this field being embedded in the payload
    /// itself to tell "consume this" apart from "not addressed to me",
    /// since nothing at the radio layer filters by destination (see
    /// lora-server's sportident.rs for the full doc comment on this).
    ///
    /// `.take(255)` caps the punch count at what a single `count` byte can
    /// hold — no real SI card carries anywhere near that many punches.
    pub fn to_payload(&self, origin: u16, dest: u16) -> Vec<u8> {
        let punches: Vec<_> = self.punches.iter().take(255).collect();
        let mut buf = Vec::with_capacity(10 + punches.len() * 5);
        buf.push(TAG_PUNCH);
        buf.extend_from_slice(&origin.to_be_bytes());
        buf.extend_from_slice(&dest.to_be_bytes());
        buf.extend_from_slice(&self.card_id.to_be_bytes());
        buf.push(punches.len() as u8);
        for p in punches {
            buf.push(p.station);
            buf.extend_from_slice(&p.time_s.to_be_bytes());
        }
        buf
    }
}

#[derive(Debug)]
pub enum SiEvent {
    CardReadout(CardReadout),
    CardRemoved,
}

#[derive(Debug, Clone, Copy)]
enum CardType { Si5, Si6, Si9 }

#[derive(Debug)]
enum ParsedPacket {
    CardInserted { card_type: CardType, series: u8, card_id: u32 },
    CardRemoved,
    CardData { data: Vec<u8> },
    Punch { control: u16, data: Vec<u8> },
    BackupRecord { control: u16, data: Vec<u8> },
    SysVal { data: Vec<u8> },
    /// Reply to GET/SET TIME: the 7 time bytes (station code stripped).
    Time { data: Vec<u8> },
}

// ─── CRC-16 (SportIdent's own algorithm) — see lora-server/src/sportident.rs
// for the full derivation notes; ported verbatim. ────────────────────────────

fn crc16(data: &[u8]) -> u16 {
    if data.is_empty() { return 0; }

    let mut crc: u16 = if data.len() >= 2 {
        ((data[0] as u16) << 8) | data[1] as u16
    } else {
        (data[0] as u16) << 8
    };

    let rest = if data.len() > 2 { &data[2..] } else { &[][..] };
    if rest.is_empty() {
        return crc;
    }

    let mut padded = rest.to_vec();
    if padded.len() % 2 == 0 {
        padded.extend_from_slice(&[0, 0]);
    } else {
        padded.push(0);
    }

    for chunk in padded.chunks_exact(2) {
        let mut val: u16 = ((chunk[0] as u16) << 8) | chunk[1] as u16;
        for _ in 0..16 {
            let crc_top = crc & 0x8000 != 0;
            let val_top = val & 0x8000 != 0;
            crc <<= 1;
            if val_top { crc = crc.wrapping_add(1); }
            if crc_top { crc ^= 0x8005; }
            val <<= 1;
        }
    }

    crc
}

fn build_command(cmd: u8, data: &[u8]) -> Vec<u8> {
    let mut pkt = vec![WAKEUP, STX, cmd, data.len() as u8];
    pkt.extend_from_slice(data);
    let crc = crc16(&pkt[2..]);
    pkt.extend_from_slice(&[(crc >> 8) as u8, crc as u8]);
    pkt.push(ETX);
    pkt
}

// ─── SI card reader, generic over the byte transport ───────────────────────

pub struct SiReader<T: Read + Write> {
    port: T,
    buf: Vec<u8>,
    pending: Option<(CardType, u8, u32)>,
    next_backup_offset: Option<u32>,
    recovery_pending: bool,
    /// Packets that arrived while waiting for a GET/SET TIME reply; handled
    /// by the next read_event calls so no punch is lost.
    deferred: std::collections::VecDeque<ParsedPacket>,
    /// The 12-hour time (s) of the last autosend punch, for the SI clock check.
    last_autosend_12h: Option<u32>,
    /// Deferred punches stamped before a SET TIME: they don't count for the
    /// clock check (they'd bring the old offset back).
    stale_deferred_punches: usize,
}

impl<T: Read + Write> SiReader<T> {
    /// Access to the underlying transport — e.g. so a caller can check a
    /// transport-specific hotplug/disconnect signal (`sportident.rs` itself
    /// stays generic over `T` and doesn't know about any such signal).
    pub fn transport(&self) -> &T {
        &self.port
    }

    pub fn new(port: T) -> Self {
        let mut reader = Self {
            port, buf: Vec::new(), pending: None,
            next_backup_offset: None, recovery_pending: false,
            deferred: std::collections::VecDeque::new(),
            last_autosend_12h: None,
            stale_deferred_punches: 0,
        };
        reader.log_protocol_config();
        reader
    }

    fn send(&mut self, cmd: u8, data: &[u8]) -> anyhow::Result<()> {
        self.port.write_all(&build_command(cmd, data))?;
        Ok(())
    }

    fn request(&mut self, cmd: u8, data: &[u8], timeout: Duration) -> anyhow::Result<ParsedPacket> {
        self.send(cmd, data)?;
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let mut tmp = [0u8; 256];
            match self.port.read(&mut tmp) {
                Ok(n) if n > 0 => self.buf.extend_from_slice(&tmp[..n]),
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
            if let Some(pkt) = self.try_parse_packet() {
                return Ok(pkt);
            }
            if std::time::Instant::now() >= deadline {
                anyhow::bail!("no response from SI station");
            }
        }
    }

    /// The 12-hour time of day (s) of the autosend punch read last — a punch
    /// is stamped by the master's clock just now, so it shows how far that
    /// clock is off. Once per punch.
    pub fn take_autosend_time_12h(&mut self) -> Option<u32> {
        self.last_autosend_12h.take()
    }

    /// Reads the master's clock (GET TIME): the 7 bytes as si_clock reads them.
    pub fn get_time(&mut self) -> anyhow::Result<[u8; TIME_LEN]> {
        self.time_exchange(C_GET_TIME, &[])
    }

    /// Sets the master's clock (SET TIME) to `t` (si_clock::si_time_bytes).
    pub fn set_time(&mut self, t: &[u8; TIME_LEN]) -> anyhow::Result<()> {
        self.time_exchange(C_SET_TIME, t)?;
        self.stale_deferred_punches = self.deferred.iter().filter(|p| matches!(p, ParsedPacket::Punch { .. })).count();
        Ok(())
    }

    /// Sends a time command and waits for the time reply; anything else that
    /// arrives meanwhile (a punch, a card) is kept for read_event.
    fn time_exchange(&mut self, cmd: u8, data: &[u8]) -> anyhow::Result<[u8; TIME_LEN]> {
        self.send(cmd, data)?;
        let deadline = std::time::Instant::now() + TIME_TIMEOUT;
        loop {
            while let Some(pkt) = self.try_parse_packet() {
                match pkt {
                    ParsedPacket::Time { data } => {
                        return data.get(..TIME_LEN)
                            .and_then(|d| d.try_into().ok())
                            .ok_or_else(|| anyhow::anyhow!("short time reply ({} bytes)", data.len()));
                    }
                    other => self.deferred.push_back(other),
                }
            }
            if std::time::Instant::now() >= deadline {
                anyhow::bail!("no time reply from SI master");
            }
            let mut tmp = [0u8; 256];
            match self.port.read(&mut tmp) {
                Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn query_sys_val(&mut self, addr: u8) -> anyhow::Result<u8> {
        match self.request(C_GET_SYS_VAL, &[addr, 0x01], Duration::from_millis(500))? {
            ParsedPacket::SysVal { data } if data.len() >= 2 => Ok(data[1]),
            other => anyhow::bail!("unexpected response to sys-val query: {:?}", other),
        }
    }

    fn log_protocol_config(&mut self) {
        let proto = match self.query_sys_val(O_PROTO) {
            Ok(b) => b,
            Err(e) => {
                log::warn!("could not query SI station protocol config: {}", e);
                return;
            }
        };
        let ext_proto = proto & 0x01 != 0;
        let auto_send = proto & 0x02 != 0;
        let mode = self.query_sys_val(O_MODE).ok();

        match mode {
            Some(m) => log::info!(
                "SI station config: ext_proto={} auto_send={} mode=0x{:02X}",
                ext_proto, auto_send, m
            ),
            None => log::info!(
                "SI station config: ext_proto={} auto_send={} mode=<query failed>",
                ext_proto, auto_send
            ),
        }

        if mode == Some(M_CONTROL) && !(ext_proto && auto_send) {
            log::warn!(
                "SI station is in Control mode but {}{} — punches will not be sent. \
                 Enable both in SI Config+ (separate from the operating-mode setting).",
                if ext_proto { "" } else { "Extended Protocol is off " },
                if auto_send { "" } else { "Autosend is off" },
            );
        }
    }

    fn try_parse_packet(&mut self) -> Option<ParsedPacket> {
        loop {
            let stx = self.buf.iter().position(|&b| b == STX)?;
            self.buf.drain(..stx);

            if self.buf.len() < 3 { return None; }

            let cmd = self.buf[1];
            let len = self.buf[2] as usize;
            let total = 1 + 1 + 1 + len + 2 + 1;

            if self.buf.len() < total { return None; }
            if len < 2 {
                self.buf.remove(0);
                continue;
            }

            if self.buf[total - 1] != ETX {
                self.buf.remove(0);
                continue;
            }

            let crc_received = ((self.buf[3 + len] as u16) << 8) | self.buf[3 + len + 1] as u16;
            let crc_computed = crc16(&self.buf[1..3 + len]);
            if crc_received != crc_computed {
                log::warn!(
                    "SI packet CRC mismatch (cmd 0x{:02X}): got {:04X}, expected {:04X} — processing anyway",
                    cmd, crc_received, crc_computed
                );
            }

            let station = ((self.buf[3] as u16) << 8) | self.buf[4] as u16;
            let data = self.buf[5..3 + len].to_vec();
            self.buf.drain(..total);

            match cmd {
                C_TRANS_REC => return Some(ParsedPacket::Punch { control: station, data }),
                C_SI5_DET if data.len() >= 3 => {
                    return Some(ParsedPacket::CardInserted {
                        card_type: CardType::Si5, series: 0, card_id: card_id_3b(&data[0..3]),
                    });
                }
                C_SI6_DET if data.len() >= 3 => {
                    return Some(ParsedPacket::CardInserted {
                        card_type: CardType::Si6, series: data[0], card_id: card_id_3b(&data[0..3]),
                    });
                }
                C_SI9_DET if data.len() >= 4 => {
                    return Some(ParsedPacket::CardInserted {
                        card_type: CardType::Si9, series: data[0], card_id: card_id_3b(&data[1..4]),
                    });
                }
                C_SI_REM => return Some(ParsedPacket::CardRemoved),
                C_GET_SI5 | C_GET_SI6 | C_GET_SI9 => return Some(ParsedPacket::CardData { data }),
                C_GET_SYS_VAL => return Some(ParsedPacket::SysVal { data }),
                C_GET_BACKUP => return Some(ParsedPacket::BackupRecord { control: station, data }),
                C_GET_TIME | C_SET_TIME => return Some(ParsedPacket::Time { data }),
                _ => continue,
            }
        }
    }

    /// Read bytes from the transport and return the next complete SI event,
    /// if any. Returns `Ok(None)` on timeout/no-data — call in a loop.
    pub fn read_event(&mut self) -> anyhow::Result<Option<SiEvent>> {
        let mut tmp = [0u8; 256];
        match self.port.read(&mut tmp) {
            Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e.into()),
        }

        loop {
            let from_deferred = !self.deferred.is_empty();
            let Some(pkt) = self.deferred.pop_front().or_else(|| self.try_parse_packet()) else { break };
            match pkt {
                ParsedPacket::CardInserted { card_type, series, card_id } => {
                    self.pending = Some((card_type, series, card_id));
                    let get_cmd = match card_type {
                        CardType::Si5 => C_GET_SI5,
                        CardType::Si6 => C_GET_SI6,
                        CardType::Si9 => C_GET_SI9,
                    };
                    self.send(get_cmd, &[])?;
                }
                ParsedPacket::CardData { data } => {
                    if let Some((card_type, series, card_id)) = self.pending.take() {
                        if let Some(readout) = parse_card_data(card_type, series, card_id, &data) {
                            return Ok(Some(SiEvent::CardReadout(readout)));
                        }
                    }
                }
                ParsedPacket::CardRemoved => {
                    self.pending = None;
                    return Ok(Some(SiEvent::CardRemoved));
                }
                ParsedPacket::Punch { control, data } => {
                    self.track_backup_offset(&data);
                    let stale = from_deferred && self.stale_deferred_punches > 0;
                    if stale {
                        self.stale_deferred_punches -= 1;
                    }
                    if let Some(t) = data.get(PUNCH_TIME_OFFSET..PUNCH_TIME_OFFSET + 2).filter(|_| !stale) {
                        self.last_autosend_12h = Some(u16::from_be_bytes([t[0], t[1]]) as u32 % 43_200);
                    }
                    if let Some(readout) = parse_punch(control, &data, now_seconds_of_day()) {
                        return Ok(Some(SiEvent::CardReadout(readout)));
                    }
                }
                ParsedPacket::BackupRecord { control, data } => {
                    self.recovery_pending = false;
                    if let Some(off) = self.next_backup_offset {
                        self.next_backup_offset = Some(off + BACKUP_REC_LEN as u32);
                    }
                    if let Some(readout) = parse_backup_record(control, &data, now_seconds_of_day()) {
                        return Ok(Some(SiEvent::CardReadout(readout)));
                    }
                }
                ParsedPacket::SysVal { .. } | ParsedPacket::Time { .. } => {}
            }
        }

        Ok(None)
    }

    fn track_backup_offset(&mut self, data: &[u8]) {
        if data.len() < PUNCH_BACKUP_OFFSET_OFFSET + 3 { return; }
        let cur_offset = ((data[PUNCH_BACKUP_OFFSET_OFFSET] as u32) << 16)
            | ((data[PUNCH_BACKUP_OFFSET_OFFSET + 1] as u32) << 8)
            | data[PUNCH_BACKUP_OFFSET_OFFSET + 2] as u32;

        match self.next_backup_offset {
            Some(expected) if cur_offset > expected => {
                if !self.recovery_pending {
                    log::warn!(
                        "SI: gap in punch stream detected, recovering from backup memory (offset {} -> {})",
                        expected, cur_offset
                    );
                    let off = expected.to_be_bytes();
                    if self.send(C_GET_BACKUP, &[off[1], off[2], off[3], BACKUP_REC_LEN]).is_ok() {
                        self.recovery_pending = true;
                    }
                }
            }
            _ => self.next_backup_offset = Some(cur_offset + BACKUP_REC_LEN as u32),
        }
    }
}

// ─── Card data parsing (verbatim port) ──────────────────────────────────────

fn card_id_3b(b: &[u8]) -> u32 {
    ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32
}

fn parse_card_data(card_type: CardType, series: u8, card_id: u32, data: &[u8]) -> Option<CardReadout> {
    match card_type {
        CardType::Si9 => match CardSeries::from_byte(series) {
            CardSeries::Si10Or11 => parse_4byte_punches(
                card_id, data, SI1011_PUNCH_COUNT_OFFSET, SI1011_PUNCH_START_OFFSET, SI1011_PUNCH_MAX,
            ),
            _ => parse_4byte_punches(
                card_id, data, SI9_PUNCH_COUNT_OFFSET, SI9_PUNCH_START_OFFSET, SI9_PUNCH_MAX,
            ),
        },
        CardType::Si6 => parse_4byte_punches(
            card_id, data, SI6_PUNCH_COUNT_OFFSET, SI6_PUNCH_START_OFFSET, SI6_PUNCH_MAX,
        ),
        CardType::Si5 => parse_si5(card_id, data),
    }
}

fn parse_4byte_punches(
    card_id: u32, data: &[u8], count_offset: usize, start_offset: usize, punch_max: usize,
) -> Option<CardReadout> {
    if data.len() <= start_offset { return None; }

    let punch_count = (*data.get(count_offset)? as usize).min(punch_max);
    let max = (data.len() - start_offset) / 4;
    let count = punch_count.min(max);

    let mut punches = Vec::with_capacity(count);
    for i in 0..count {
        let off = start_offset + i * 4;
        let rec = &data[off..off + 4];
        let station = rec[REC_CN];
        if station == 0 { break; }
        let pm = rec[REC_PTD] & 0x01 != 0;
        let time_s = ((rec[REC_PTH] as u32) << 8) | rec[REC_PTL] as u32;
        let time_s = time_s + if pm { 43_200 } else { 0 };
        punches.push(ControlPunch { station, time_s });
    }

    Some(CardReadout { card_id, punches })
}

fn parse_si5(card_id: u32, data: &[u8]) -> Option<CardReadout> {
    if data.len() <= SI5_PUNCH_START_OFFSET { return None; }

    let punch_count = (*data.get(SI5_PUNCH_COUNT_OFFSET)? as usize)
        .saturating_sub(1)
        .min(SI5_PUNCH_MAX);

    let mut punches = Vec::with_capacity(punch_count);
    let mut i = SI5_PUNCH_START_OFFSET;
    for _ in 0..punch_count {
        if (i - SI5_PUNCH_START_OFFSET).is_multiple_of(16) {
            i += 1;
        }
        if i + SI5_REC_LEN > data.len() { break; }
        let rec = &data[i..i + SI5_REC_LEN];
        let station = rec[SI5_REC_CN];
        let time_s = ((rec[SI5_REC_PTH] as u32) << 8) | rec[SI5_REC_PTL] as u32;
        punches.push(ControlPunch { station, time_s });
        i += SI5_REC_LEN;
    }

    Some(CardReadout { card_id, punches })
}

fn parse_punch(control: u16, data: &[u8], now_s: u32) -> Option<CardReadout> {
    if data.len() < PUNCH_TIME_OFFSET + 2 { return None; }

    let card_id = card_id_3b(&data[PUNCH_CARD_OFFSET + 1..PUNCH_CARD_OFFSET + 4]);

    let raw_time = ((data[PUNCH_TIME_OFFSET] as u32) << 8) | data[PUNCH_TIME_OFFSET + 1] as u32;
    if raw_time >= 86_400 { return None; }
    let time_s = resolve_autosend_time(raw_time % 43_200, now_s);

    let station = (control & 0xFF) as u8;
    Some(CardReadout { card_id, punches: vec![ControlPunch { station, time_s }] })
}

fn parse_backup_record(control: u16, data: &[u8], now_s: u32) -> Option<CardReadout> {
    const ECHO_LEN: usize = 3;
    if data.len() < ECHO_LEN + PUNCH_TIME_OFFSET + 2 { return None; }
    let record = &data[ECHO_LEN..];

    let card_id = card_id_3b(&record[0..3]);
    let raw_time = ((record[PUNCH_TIME_OFFSET] as u32) << 8) | record[PUNCH_TIME_OFFSET + 1] as u32;
    if raw_time >= 86_400 { return None; }
    let time_s = resolve_autosend_time(raw_time % 43_200, now_s);

    let station = (control & 0xFF) as u8;
    Some(CardReadout { card_id, punches: vec![ControlPunch { station, time_s }] })
}

fn resolve_autosend_time(raw_time_s: u32, now_s: u32) -> u32 {
    const DAY: u32 = 86_400;
    const NOON: u32 = 43_200;
    let ref_s = (now_s + 2 * 3600) % DAY;

    if ref_s < NOON {
        if raw_time_s < ref_s { raw_time_s } else { raw_time_s + NOON }
    } else if raw_time_s < ref_s - NOON {
        raw_time_s + NOON
    } else {
        raw_time_s
    }
}

/// Current local wall-clock time as seconds since midnight, from the
/// beacon-synced clock (crate::clock). Before the first beacon it falls back
/// to the unsynced system clock, which can misresolve AM/PM in
/// `resolve_autosend_time`.
fn now_seconds_of_day() -> u32 {
    if let Some(s) = crate::clock::local_seconds_of_day() {
        return s;
    }
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        (tm.tm_hour as u32) * 3600 + (tm.tm_min as u32) * 60 + tm.tm_sec as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake SI master: answers each command it is sent with the frames
    /// scripted for that command byte (none = silent).
    struct FakeMaster {
        written: Vec<u8>,
        replies: std::collections::HashMap<u8, Vec<u8>>,
        pending: Vec<u8>,
    }

    impl FakeMaster {
        fn new(replies: &[(u8, Vec<u8>)]) -> Self {
            Self { written: Vec::new(), replies: replies.iter().cloned().collect(), pending: Vec::new() }
        }
    }

    impl Read for FakeMaster {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            if self.pending.is_empty() {
                std::thread::sleep(Duration::from_millis(1));
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            let n = out.len().min(self.pending.len());
            out[..n].copy_from_slice(&self.pending[..n]);
            self.pending.drain(..n);
            Ok(n)
        }
    }

    impl Write for FakeMaster {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.written.extend_from_slice(b);
            if b.len() > 2 {
                if let Some(r) = self.replies.get(&b[2]) {
                    self.pending.extend_from_slice(r);
                }
            }
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A frame as a station sends it: STX cmd len station(2) data CRC ETX.
    fn frame(cmd: u8, station: u16, data: &[u8]) -> Vec<u8> {
        let mut body = vec![cmd, (data.len() + 2) as u8];
        body.extend_from_slice(&station.to_be_bytes());
        body.extend_from_slice(data);
        let crc = crc16(&body).to_be_bytes();
        let mut f = vec![STX];
        f.extend_from_slice(&body);
        f.extend_from_slice(&[crc[0], crc[1], ETX]);
        f
    }

    const MIDNIGHT: [u8; 7] = [0x00, 0x01, 0x01, 0x0C, 0x00, 0x00, 0x00];

    #[test]
    fn get_time_sends_f7_and_skips_the_station_code() {
        let t = [26, 12, 8, 0x05, 0x7F, 0x85, 0];
        let mut r = SiReader::new(FakeMaster::new(&[(C_GET_TIME, frame(C_GET_TIME, 10, &t))]));
        let sent_before = r.transport().written.len();
        assert_eq!(r.get_time().unwrap(), t);
        let req = &r.transport().written[sent_before..];
        let crc = crc16(&[C_GET_TIME, 0]).to_be_bytes();
        assert_eq!(req, [WAKEUP, STX, 0xF7, 0x00, crc[0], crc[1], ETX]);
    }

    #[test]
    fn set_time_sends_f6_with_the_seven_bytes() {
        let mut r = SiReader::new(FakeMaster::new(&[(C_SET_TIME, frame(C_SET_TIME, 10, &MIDNIGHT))]));
        let sent_before = r.transport().written.len();
        r.set_time(&MIDNIGHT).unwrap();
        let req = &r.transport().written[sent_before..];
        let mut body = vec![0xF6, 7];
        body.extend_from_slice(&MIDNIGHT);
        let crc = crc16(&body).to_be_bytes();
        let mut want = vec![WAKEUP, STX];
        want.extend_from_slice(&body);
        want.extend_from_slice(&[crc[0], crc[1], ETX]);
        assert_eq!(req, want.as_slice());
    }

    #[test]
    fn short_time_reply_is_an_error() {
        let mut r = SiReader::new(FakeMaster::new(&[(C_GET_TIME, frame(C_GET_TIME, 10, &[1, 2, 3]))]));
        assert!(r.get_time().is_err());
    }

    #[test]
    fn silent_master_times_out() {
        let mut r = SiReader::new(FakeMaster::new(&[]));
        let started = std::time::Instant::now();
        assert!(r.get_time().is_err());
        assert!(r.set_time(&MIDNIGHT).is_err());
        assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
    }

    #[test]
    fn autosend_punch_time_is_kept_for_the_clock_check() {
        let mut r = SiReader::new(FakeMaster::new(&[]));
        // card 0x010203, 12-hour time 0x7F85 (9:04:05), backup offset 0.
        r.port.pending.extend(frame(C_TRANS_REC, 31, &[0, 1, 2, 3, 0x01, 0x7F, 0x85, 0, 0, 0, 0]));
        assert!(matches!(r.read_event().unwrap(), Some(SiEvent::CardReadout(_))));
        assert_eq!(r.take_autosend_time_12h(), Some(0x7F85));
        assert_eq!(r.take_autosend_time_12h(), None, "taken once");
    }

    #[test]
    fn punch_held_back_during_set_time_does_not_count_for_the_clock() {
        // Stamped by the master's old clock while SET TIME was under way.
        let mut reply = frame(C_TRANS_REC, 31, &[0, 1, 2, 3, 0x01, 0x7F, 0x85, 0, 0, 0, 0]);
        reply.extend(frame(C_SET_TIME, 10, &MIDNIGHT));
        let mut r = SiReader::new(FakeMaster::new(&[(C_SET_TIME, reply)]));
        r.set_time(&MIDNIGHT).unwrap();
        assert!(matches!(r.read_event().unwrap(), Some(SiEvent::CardReadout(_))), "the punch itself is kept");
        assert_eq!(r.take_autosend_time_12h(), None);
    }

    #[test]
    fn events_arriving_during_get_time_are_kept() {
        let mut reply = frame(C_SI_REM, 10, &[]);
        reply.extend(frame(C_GET_TIME, 10, &MIDNIGHT));
        let mut r = SiReader::new(FakeMaster::new(&[(C_GET_TIME, reply)]));
        assert_eq!(r.get_time().unwrap(), MIDNIGHT);
        assert!(matches!(r.read_event().unwrap(), Some(SiEvent::CardRemoved)), "card-removed was lost");
    }

    #[test]
    fn test_crc16_two_bytes_is_just_the_seed() {
        assert_eq!(crc16(&[0xAB, 0xCD]), 0xABCD);
    }

    #[test]
    fn test_parse_punch_decodes_card_and_control() {
        let data = [0x01, 0x0F, 0x42, 0x40, 0x00, 0x70, 0x80];
        let now_s = 8 * 3600 + 5;
        let readout = parse_punch(33, &data, now_s).unwrap();

        assert_eq!(readout.card_id, 0x0F4240);
        assert_eq!(readout.punches.len(), 1);
        assert_eq!(readout.punches[0].station, 33);
        assert_eq!(readout.punches[0].time_s, 8 * 3600);
    }

    #[test]
    fn test_to_payload_matches_lora_server_wire_format() {
        let readout = CardReadout {
            card_id: 0x0F4240,
            punches: vec![ControlPunch { station: 33, time_s: 36070 }],
        };
        // tag=0x01, origin=10 (0x000A), dest=1 (0x0001), card_id=0x000F4240,
        // count=1, station=33 (0x21), time_s=36070 (0x00008CE6) — must match
        // lora-server's own CardReadout::to_payload exactly.
        assert_eq!(
            readout.to_payload(10, 1),
            vec![0x01, 0x00, 0x0A, 0x00, 0x01, 0x00, 0x0F, 0x42, 0x40, 0x01, 0x21, 0x00, 0x00, 0x8C, 0xE6]
        );
    }
}
