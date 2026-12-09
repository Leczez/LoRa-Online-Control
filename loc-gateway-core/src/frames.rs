//! What a gateway does with a frame it hears, and the frames it sends
//! itself — byte for byte what the server sent before gateways existed
//! (loc-server's tests compare the two).

use crate::sync::{to_hex, RelayedFrame};

const TAG_PUNCH: u8 = 0x01;
const TAG_PUNCH_ACK: u8 = 0x02;
const TAG_BEACON: u8 = 0x04;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Incoming {
    /// A PUNCH frame: `[0x01][origin u16][dest u16][card u32][count]…`.
    Punch { origin: u16, dest: u16 },
    /// A node's boot report `VERSION <origin> <version>`.
    Version { origin: u16 },
    Other,
}

pub fn classify(payload: &[u8]) -> Incoming {
    if payload.first() == Some(&TAG_PUNCH) && payload.len() >= 10 {
        let origin = u16::from_be_bytes([payload[1], payload[2]]);
        let dest = u16::from_be_bytes([payload[3], payload[4]]);
        return Incoming::Punch { origin, dest };
    }
    if let Some(rest) = std::str::from_utf8(payload).ok().and_then(|s| s.strip_prefix("VERSION ")) {
        if let Some(origin) = rest.split(' ').next().and_then(|o| o.parse().ok()) {
            return Incoming::Version { origin };
        }
    }
    Incoming::Other
}

/// The PACK for a PUNCH frame: `[0x02][origin u16][card u32]`.
pub fn punch_ack(payload: &[u8]) -> Option<Vec<u8>> {
    if payload.first() != Some(&TAG_PUNCH) || payload.len() < 10 {
        return None;
    }
    let mut ack = vec![TAG_PUNCH_ACK];
    ack.extend_from_slice(&payload[1..3]);
    ack.extend_from_slice(&payload[5..9]);
    Some(ack)
}

/// Confirms a node's radio settings after its boot report.
pub fn config_ack(origin: u16) -> String {
    format!("CACK {origin}")
}

/// The beacon: `[0x04][unix_s u32 BE][utc_offset i8, 15-minute units]`.
pub fn beacon(unix_s: u32, offset_quarters: i8) -> Vec<u8> {
    let mut b = vec![TAG_BEACON];
    b.extend_from_slice(&unix_s.to_be_bytes());
    b.push(offset_quarters as u8);
    b
}

/// Frames waiting for the next sync: bounded, because they are live data
/// (heartbeats, replies) — unlike punches, an old one isn't worth keeping.
pub struct FrameBuffer {
    frames: std::collections::VecDeque<(u16, Option<i16>, u64, Vec<u8>)>,
    max_frames: usize,
    max_age_ms: u64,
}

impl FrameBuffer {
    pub fn new(max_frames: usize, max_age_ms: u64) -> Self {
        Self { frames: Default::default(), max_frames, max_age_ms }
    }

    pub fn push(&mut self, src: u16, rssi: Option<i16>, payload: &[u8], now_ms: u64) {
        if self.frames.len() == self.max_frames {
            self.frames.pop_front();
        }
        self.frames.push_back((src, rssi, now_ms, payload.to_vec()));
    }

    pub fn drain(&mut self, now_ms: u64) -> Vec<RelayedFrame> {
        self.frames
            .drain(..)
            .filter(|(_, _, at, _)| now_ms.saturating_sub(*at) <= self.max_age_ms)
            .map(|(src, rssi, at, p)| RelayedFrame { src, rssi, age_ms: now_ms - at, hex: to_hex(&p) })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_punch_version_other() {
        // PUNCH: [0x01][origin u16][dest u16][card u32][count][station][time u32]
        let punch = [1, 0, 10, 0, 1, 0, 0, 4, 210, 1, 31, 0, 0, 0x8c, 0xa0];
        assert_eq!(classify(&punch), Incoming::Punch { origin: 10, dest: 1 });
        assert_eq!(classify(b"VERSION 10 0.6.0+abc"), Incoming::Version { origin: 10 });
        assert_eq!(classify(b"VERSION x 1"), Incoming::Other);
        assert_eq!(classify(&[3, 0, 0, 0, 0]), Incoming::Other);
        assert_eq!(classify(&[1, 0]), Incoming::Other, "a cut-off punch");
    }

    #[test]
    fn punch_ack_matches_wire() {
        let punch = [1, 0, 10, 0, 1, 0, 0, 4, 210, 1, 31, 0, 0, 0x8c, 0xa0];
        assert_eq!(punch_ack(&punch), Some(vec![2, 0, 10, 0, 0, 4, 210]));
        assert_eq!(punch_ack(&[3]), None);
    }

    #[test]
    fn config_ack_text() {
        assert_eq!(config_ack(10), "CACK 10");
    }

    #[test]
    fn beacon_bytes() {
        assert_eq!(beacon(1_765_219_445, 4), vec![4, 0x69, 0x37, 0x1C, 0x75, 4]);
        assert_eq!(beacon(0, -20), vec![4, 0, 0, 0, 0, 0xEC]);
    }

    #[test]
    fn frame_buffer_bounds() {
        let mut b = FrameBuffer::new(200, 600_000);
        for i in 0..201u16 {
            b.push(i, None, &[3], 1_000);
        }
        let out = b.drain(2_000);
        assert_eq!(out.len(), 200);
        assert_eq!(out[0].src, 1, "the oldest was dropped");
        assert_eq!(out[0].age_ms, 1_000);
        assert!(b.drain(2_000).is_empty(), "drained");
        b.push(5, None, &[3], 0);
        assert!(b.drain(600_001).is_empty(), "older than 10 min");
    }
}
