// lora-server/src/firmware.rs
//
// The esp32-node firmware build published for OTA updates (see
// docs/superpowers/specs/2026-12-05-ota-updates-design.md): deploy.py puts
// `esp32-node.bin` and `esp32-node.version` in LORA_FIRMWARE_DIR, and the
// web server hands both to nodes.

use std::path::Path;

/// File names inside LORA_FIRMWARE_DIR.
pub const BIN_FILE: &str = "esp32-node.bin";
pub const VERSION_FILE: &str = "esp32-node.version";

/// One published build: `<version> <size> <sha256-hex>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirmwareMeta {
    pub version: String,
    pub size: u64,
    pub sha256: String,
}

impl FirmwareMeta {
    /// The version line as served to nodes (with a trailing newline).
    pub fn line(&self) -> String {
        format!("{} {} {}\n", self.version, self.size, self.sha256)
    }
}

/// Parses a version line; `None` unless it has exactly three tokens, a
/// numeric size and a 64-character lowercase hex SHA-256.
pub fn parse_version_line(line: &str) -> Option<FirmwareMeta> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let [version, size, sha256] = words[..] else { return None };
    let size = size.parse().ok()?;
    let hex_ok = sha256.len() == 64 && sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    hex_ok.then(|| FirmwareMeta { version: version.to_string(), size, sha256: sha256.to_string() })
}

/// The published build in `dir`, if both files are there and the binary's
/// length matches the version line.
pub fn load(dir: &Path) -> Option<FirmwareMeta> {
    let meta = parse_version_line(&std::fs::read_to_string(dir.join(VERSION_FILE)).ok()?)?;
    let len = std::fs::metadata(dir.join(BIN_FILE)).ok()?.len();
    (len == meta.size).then_some(meta)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("fw-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parse_version_line_accepts_valid() {
        let m = parse_version_line(&format!("0.4.0+a1b2c3d4 669856 {SHA}\n")).unwrap();
        assert_eq!(m, FirmwareMeta { version: "0.4.0+a1b2c3d4".into(), size: 669856, sha256: SHA.into() });
        assert_eq!(m.line(), format!("0.4.0+a1b2c3d4 669856 {SHA}\n"));
    }

    #[test]
    fn parse_version_line_rejects_bad() {
        for bad in [
            format!("0.4.0 {SHA}"),
            format!("0.4.0 big {SHA}"),
            format!("0.4.0 12 {}", &SHA[1..]),
            format!("0.4.0 12 {}", SHA.to_uppercase()),
            format!("0.4.0 12 {SHA} extra"),
            String::new(),
        ] {
            assert_eq!(parse_version_line(&bad), None, "{bad}");
        }
    }

    #[test]
    fn load_requires_matching_bin_size() {
        let dir = temp_dir("load");
        assert_eq!(load(&dir), None);
        std::fs::write(dir.join(BIN_FILE), b"abcd").unwrap();
        std::fs::write(dir.join(VERSION_FILE), format!("0.4.0+x 4 {SHA}\n")).unwrap();
        assert_eq!(load(&dir).map(|m| m.size), Some(4));
        std::fs::write(dir.join(BIN_FILE), b"abc").unwrap();
        assert_eq!(load(&dir), None);
        std::fs::write(dir.join(VERSION_FILE), "garbage").unwrap();
        assert_eq!(load(&dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
