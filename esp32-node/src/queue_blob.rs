//! The gateway's punch queue packed for NVS (nvs_queue.rs): NVS is 24 KB, so
//! a compact binary form rather than JSON. Pure, host-tested.
//!
//! `[1][next_seq u64][n u16]{[seq u64][src u16][rssi i16, MIN = none][len u8][payload]}
//!  [m u8]{[len u8][payload]}` — the time a punch was heard isn't kept (it
//! only feeds the "age" shown on the server).

use loc_gateway_core::queue::{Saved, StoredPunch};

const VERSION: u8 = 1;

pub fn pack(saved: &Saved) -> Vec<u8> {
    let mut b = vec![VERSION];
    b.extend_from_slice(&saved.next_seq.to_be_bytes());
    b.extend_from_slice(&(saved.punches.len() as u16).to_be_bytes());
    for p in &saved.punches {
        b.extend_from_slice(&p.seq.to_be_bytes());
        b.extend_from_slice(&p.src.to_be_bytes());
        b.extend_from_slice(&p.rssi.unwrap_or(i16::MIN).to_be_bytes());
        b.push(p.payload.len().min(255) as u8);
        b.extend_from_slice(&p.payload[..p.payload.len().min(255)]);
    }
    b.push(saved.recent.len().min(255) as u8);
    for r in saved.recent.iter().take(255) {
        b.push(r.len().min(255) as u8);
        b.extend_from_slice(&r[..r.len().min(255)]);
    }
    b
}

pub fn unpack(blob: &[u8]) -> Option<Saved> {
    let mut at = 0usize;
    let mut take = |n: usize| -> Option<&[u8]> {
        let s = blob.get(at..at + n)?;
        at += n;
        Some(s)
    };
    if take(1)? != [VERSION] {
        return None;
    }
    let next_seq = u64::from_be_bytes(take(8)?.try_into().ok()?);
    let n = u16::from_be_bytes(take(2)?.try_into().ok()?);
    let mut punches = Vec::with_capacity(n as usize);
    for _ in 0..n {
        let seq = u64::from_be_bytes(take(8)?.try_into().ok()?);
        let src = u16::from_be_bytes(take(2)?.try_into().ok()?);
        let rssi = i16::from_be_bytes(take(2)?.try_into().ok()?);
        let len = take(1)?[0] as usize;
        let payload = take(len)?.to_vec();
        punches.push(StoredPunch { seq, src, rssi: (rssi != i16::MIN).then_some(rssi), at_ms: 0, payload });
    }
    let m = take(1)?[0];
    let mut recent = Vec::with_capacity(m as usize);
    for _ in 0..m {
        let len = take(1)?[0] as usize;
        recent.push(take(len)?.to_vec());
    }
    Some(Saved { next_seq, punches, recent })
}

#[cfg(test)]
mod tests {
    use super::*;
    use loc_gateway_core::queue::{Saved, StoredPunch};

    #[test]
    fn nvs_blob_pack_roundtrip() {
        let saved = Saved {
            next_seq: 42,
            punches: vec![
                StoredPunch { seq: 40, src: 10, rssi: Some(-97), at_ms: 0, payload: vec![1, 0, 10, 0, 1, 0, 0, 4, 210, 0] },
                StoredPunch { seq: 41, src: 11, rssi: None, at_ms: 0, payload: vec![1; 15] },
            ],
            recent: vec![vec![1, 2, 3]],
        };
        let blob = pack(&saved);
        assert_eq!(unpack(&blob), Some(saved));
        assert!(blob.len() < 70, "{}", blob.len());
    }

    #[test]
    fn times_are_not_kept() {
        let saved = Saved {
            next_seq: 2,
            punches: vec![StoredPunch { seq: 1, src: 10, rssi: None, at_ms: 12345, payload: vec![1] }],
            recent: vec![],
        };
        assert_eq!(unpack(&pack(&saved)).unwrap().punches[0].at_ms, 0);
    }

    #[test]
    fn garbage_is_none() {
        assert_eq!(unpack(&[]), None);
        assert_eq!(unpack(&[2, 0, 0]), None, "unknown version");
        let mut blob = pack(&Saved { next_seq: 1, punches: vec![], recent: vec![] });
        blob.truncate(4);
        assert_eq!(unpack(&blob), None, "cut short");
    }
}
