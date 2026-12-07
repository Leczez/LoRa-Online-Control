//! Pure helpers for OTA updates (no ESP-IDF), so they can be tested on the
//! host: the version line lora-server serves at `/firmware/esp32-node`, and
//! SemVer precedence. See docs/superpowers/specs/2026-12-05-ota-updates-design.md.

/// Size of each OTA app slot in partitions.csv (`ota_0`, `ota_1`).
pub const SLOT_SIZE: u32 = 0x1F0000;

/// `<version> <size> <sha256-hex> <board>` as served by lora-server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionLine {
    pub version: String,
    pub size: u32,
    pub sha256: [u8; 32],
    /// The board the image was built for (`proto`, `pcb-v1`).
    pub board: String,
}

/// Parses a version line; `None` if malformed or the image can't fit a slot.
pub fn parse_version_line(s: &str) -> Option<VersionLine> {
    let words: Vec<&str> = s.split_whitespace().collect();
    let [version, size, hex, board] = words[..] else { return None };
    let size: u32 = size.parse().ok()?;
    if size > SLOT_SIZE || hex.len() != 64 {
        return None;
    }
    let mut sha256 = [0u8; 32];
    for (i, byte) in sha256.iter_mut().enumerate() {
        let digit = |c: u8| match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            _ => None,
        };
        *byte = digit(hex.as_bytes()[2 * i])? << 4 | digit(hex.as_bytes()[2 * i + 1])?;
    }
    Some(VersionLine { version: version.to_string(), size, sha256, board: board.to_string() })
}

/// `MAJOR.MINOR.PATCH` and the pre-release identifiers (empty = release).
fn split_semver(v: &str) -> Option<([u64; 3], Vec<&str>)> {
    let v = v.split('+').next()?;
    let (core, pre) = match v.split_once('-') {
        Some((c, p)) => (c, p.split('.').collect()),
        None => (v, Vec::new()),
    };
    let nums: Vec<u64> = core.split('.').map(|n| n.parse().ok()).collect::<Option<_>>()?;
    let [major, minor, patch] = nums[..] else { return None };
    if pre.iter().any(|p: &&str| p.is_empty()) {
        return None;
    }
    Some(([major, minor, patch], pre))
}

/// Whether `candidate` has higher SemVer precedence than `running` (build
/// metadata ignored). `None` if either isn't a SemVer version.
pub fn is_newer(candidate: &str, running: &str) -> Option<bool> {
    use std::cmp::Ordering;
    let (a_core, a_pre) = split_semver(candidate)?;
    let (b_core, b_pre) = split_semver(running)?;
    let pre_cmp = || -> Ordering {
        // SemVer 2.0.0 §11: a release outranks its pre-releases; otherwise
        // compare identifiers left to right, numbers numerically and below
        // text, a longer list winning a tie.
        match (a_pre.is_empty(), b_pre.is_empty()) {
            (true, true) => return Ordering::Equal,
            (true, false) => return Ordering::Greater,
            (false, true) => return Ordering::Less,
            _ => {}
        }
        for (x, y) in a_pre.iter().zip(&b_pre) {
            let ord = match (x.parse::<u64>(), y.parse::<u64>()) {
                (Ok(x), Ok(y)) => x.cmp(&y),
                (Ok(_), Err(_)) => Ordering::Less,
                (Err(_), Ok(_)) => Ordering::Greater,
                (Err(_), Err(_)) => x.cmp(y),
            };
            if ord != Ordering::Equal {
                return ord;
            }
        }
        a_pre.len().cmp(&b_pre.len())
    };
    Some(a_core.cmp(&b_core).then_with(pre_cmp) == Ordering::Greater)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn parse_version_line_accepts_valid() {
        let v = parse_version_line(&format!("0.4.0+a1b2c3d4 669856 {SHA} pcb-v1\n")).unwrap();
        assert_eq!(v.version, "0.4.0+a1b2c3d4");
        assert_eq!(v.board, "pcb-v1");
        assert_eq!(v.size, 669856);
        assert_eq!(v.sha256[0], 0x01);
        assert_eq!(v.sha256[31], 0xef);
    }

    #[test]
    fn parse_version_line_rejects_bad() {
        for bad in [
            format!("0.4.0 12 {SHA}"), // the old line without a board
            format!("0.4.0 12 {SHA} proto extra"),
            format!("0.4.0 {SHA}"),
            format!("0.4.0 big {SHA}"),
            format!("0.4.0 12 {}", &SHA[1..]),
            format!("0.4.0 12 {}", SHA.to_uppercase()),
            format!("0.4.0 2031617 {SHA} proto"),
            String::new(),
        ] {
            assert_eq!(parse_version_line(&bad), None, "{bad}");
        }
        assert!(parse_version_line(&format!("0.4.0 2031616 {SHA} proto")).is_some());
    }

    #[test]
    fn is_newer_compares_semver_precedence() {
        assert_eq!(is_newer("0.4.0+a", "0.3.0+b"), Some(true));
        assert_eq!(is_newer("0.4.0+a", "0.4.0+b.dirty"), Some(false));
        assert_eq!(is_newer("0.10.0", "0.9.9"), Some(true));
        assert_eq!(is_newer("0.3.9", "0.4.0"), Some(false));
        assert_eq!(is_newer("x", "0.1.0"), None);
        assert_eq!(is_newer("0.1.0", "0.1"), None);
    }

    #[test]
    fn is_newer_handles_pre_releases() {
        assert_eq!(is_newer("0.4.0", "0.4.0-rc.1"), Some(true));
        assert_eq!(is_newer("0.4.0-rc.1", "0.4.0"), Some(false));
        assert_eq!(is_newer("0.4.0-rc.2", "0.4.0-rc.10"), Some(false));
        assert_eq!(is_newer("0.4.0-rc.10+x", "0.4.0-rc.2+y"), Some(true));
        assert_eq!(is_newer("1.0.0-alpha", "1.0.0-alpha.1"), Some(false));
        assert_eq!(is_newer("1.0.0-alpha.beta", "1.0.0-alpha.1"), Some(true));
        assert_eq!(is_newer("1.0.0-beta", "1.0.0-alpha.beta"), Some(true));
    }
}
