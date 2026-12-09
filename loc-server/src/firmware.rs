// lora-server/src/firmware.rs
//
// The esp32-node firmware build published for OTA updates (see
// docs/superpowers/specs/2026-12-05-ota-updates-design.md): deploy.py puts
// `esp32-node-<board>.bin` and `esp32-node-<board>.version` in
// LORA_FIRMWARE_DIR for each node board, and the web server hands them to
// nodes (docs/superpowers/specs/2026-12-06-pcb-board-support-design.md).

use std::path::Path;

/// Node boards with their own image, and their `board=` id in CFG replies.
pub const BOARDS: [(&str, &str); 2] = [("proto", "1"), ("pcb-v1", "2")];

/// File names inside LORA_FIRMWARE_DIR.
pub fn bin_file(board: &str) -> String {
    format!("esp32-node-{board}.bin")
}
pub fn version_file(board: &str) -> String {
    format!("esp32-node-{board}.version")
}

/// The board name for a CFG `board=` id.
pub fn board_name(id: &str) -> Option<&'static str> {
    BOARDS.iter().find(|(_, i)| *i == id).map(|(name, _)| *name)
}

/// Whether `board` is one of BOARDS.
pub fn is_board(board: &str) -> bool {
    BOARDS.iter().any(|(name, _)| *name == board)
}

/// One published build: `<version> <size> <sha256-hex> <board>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirmwareMeta {
    pub version: String,
    pub size: u64,
    pub sha256: String,
    pub board: String,
}

impl FirmwareMeta {
    /// The version line as served to nodes (with a trailing newline).
    pub fn line(&self) -> String {
        format!("{} {} {} {}\n", self.version, self.size, self.sha256, self.board)
    }
}

/// Parses a version line; `None` unless it has exactly four tokens, a
/// numeric size and a 64-character lowercase hex SHA-256.
pub fn parse_version_line(line: &str) -> Option<FirmwareMeta> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let [version, size, sha256, board] = words[..] else { return None };
    let size = size.parse().ok()?;
    let hex_ok = sha256.len() == 64 && sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    hex_ok.then(|| FirmwareMeta { version: version.to_string(), size, sha256: sha256.to_string(), board: board.to_string() })
}

/// `board`'s published build in `dir`, if both files are there, the line
/// names that board and the binary's length matches it.
pub fn load(dir: &Path, board: &str) -> Option<FirmwareMeta> {
    let meta = parse_version_line(&std::fs::read_to_string(dir.join(version_file(board))).ok()?)?;
    let len = std::fs::metadata(dir.join(bin_file(board))).ok()?.len();
    (len == meta.size && meta.board == board).then_some(meta)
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
        let m = parse_version_line(&format!("0.4.0+a1b2c3d4 669856 {SHA} pcb-v1\n")).unwrap();
        assert_eq!(m, FirmwareMeta { version: "0.4.0+a1b2c3d4".into(), size: 669856, sha256: SHA.into(), board: "pcb-v1".into() });
        assert_eq!(m.line(), format!("0.4.0+a1b2c3d4 669856 {SHA} pcb-v1\n"));
    }

    #[test]
    fn parse_version_line_rejects_bad() {
        for bad in [
            format!("0.4.0 12 {SHA}"), // no board (the old single-image line)
            format!("0.4.0 12 {SHA} proto extra"),
            format!("0.4.0 {SHA}"),
            format!("0.4.0 big {SHA}"),
            format!("0.4.0 12 {}", &SHA[1..]),
            format!("0.4.0 12 {}", SHA.to_uppercase()),
            String::new(),
        ] {
            assert_eq!(parse_version_line(&bad), None, "{bad}");
        }
    }

    #[test]
    fn load_refuses_a_line_for_another_board() {
        let dir = temp_dir("board");
        std::fs::write(dir.join(bin_file("proto")), b"abcd").unwrap();
        std::fs::write(dir.join(version_file("proto")), format!("0.4.0+x 4 {SHA} pcb-v1\n")).unwrap();
        assert_eq!(load(&dir, "proto"), None);
        assert_eq!((board_name("1"), board_name("2"), board_name("9")), (Some("proto"), Some("pcb-v1"), None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_requires_matching_bin_size() {
        let dir = temp_dir("load");
        assert_eq!(load(&dir, "proto"), None);
        std::fs::write(dir.join(bin_file("proto")), b"abcd").unwrap();
        std::fs::write(dir.join(version_file("proto")), format!("0.4.0+x 4 {SHA} proto\n")).unwrap();
        assert_eq!(load(&dir, "proto").map(|m| m.size), Some(4));
        assert_eq!(load(&dir, "pcb-v1"), None, "other board has nothing published");
        std::fs::write(dir.join(bin_file("proto")), b"abc").unwrap();
        assert_eq!(load(&dir, "proto"), None);
        std::fs::write(dir.join(version_file("proto")), "garbage").unwrap();
        assert_eq!(load(&dir, "proto"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
