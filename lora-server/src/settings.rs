// lora-server/src/settings.rs
//
// Operator settings changed from the web page and saved in the punch
// database (punch_buffer.rs's settings table), so they survive a restart —
// unlike the competition ID, which starts from its env value every boot.

use std::sync::{Arc, Mutex};

/// Keys in the punch database's settings table.
pub const KEY_EXPECTED_NODES: &str = "expected_nodes";
pub const KEY_TEST_CARD_ID: &str = "test_card_id";
pub const KEY_COMPETITION_ID: &str = "competition_id";

/// The competition ID saved from a page (lora-server's own, or the
/// competition monitor) if there is one, else LORA_COMPETITION_ID — so a
/// change made at an event survives a restart.
pub fn initial_competition_id(buffer: &crate::punch_buffer::PunchBuffer, from_args: &str) -> String {
    match buffer.get_setting(KEY_COMPETITION_ID) {
        Ok(Some(saved)) if !saved.trim().is_empty() => saved,
        Ok(_) => from_args.to_string(),
        Err(e) => {
            log::error!("failed to read the saved competition ID, using LORA_COMPETITION_ID: {e}");
            from_args.to_string()
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OperatorSettings {
    /// Nodes the dashboard should expect to hear from. Empty = feature off.
    pub expected_nodes: Vec<u16>,
    /// Card number used for every test punch. None = test punches refused.
    pub test_card_id: Option<u32>,
}

pub type SharedSettings = Arc<Mutex<OperatorSettings>>;

/// "10, 12,,12" -> [10, 12]: commas and whitespace separate, blanks and
/// duplicates are ignored, the result is sorted. Any other token is an
/// error naming it, so a typo on a phone can't silently drop a node.
pub fn parse_expected_nodes(s: &str) -> Result<Vec<u16>, String> {
    let mut nodes = Vec::new();
    for token in s.split(|c: char| c == ',' || c.is_whitespace()).filter(|t| !t.is_empty()) {
        let n: u16 = token.parse().map_err(|_| format!("not a node address: {token}"))?;
        nodes.push(n);
    }
    nodes.sort_unstable();
    nodes.dedup();
    Ok(nodes)
}

/// Empty -> no test card; otherwise a card number.
pub fn parse_test_card(s: &str) -> Result<Option<u32>, String> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    s.parse().map(Some).map_err(|_| format!("not a card number: {s}"))
}

/// Saved values win over the env/CLI starting values. A saved value that no
/// longer parses (hand-edited DB) falls back to the starting value.
pub fn load(buffer: &crate::punch_buffer::PunchBuffer, args_expected: &str, args_test_card: Option<u32>) -> OperatorSettings {
    let saved = |key: &str| buffer.get_setting(key).unwrap_or_else(|e| {
        log::error!("failed to read saved setting {key}: {e}");
        None
    });
    let expected_nodes = saved(KEY_EXPECTED_NODES)
        .and_then(|v| parse_expected_nodes(&v).ok())
        .or_else(|| parse_expected_nodes(args_expected).inspect_err(|e| log::error!("LORA_EXPECTED_NODES: {e}")).ok())
        .unwrap_or_default();
    let test_card_id = match saved(KEY_TEST_CARD_ID).map(|v| parse_test_card(&v)) {
        Some(Ok(card)) => card,
        _ => args_test_card,
    };
    OperatorSettings { expected_nodes, test_card_id }
}

/// Comma-separated form, as stored and shown in the web form.
pub fn format_expected_nodes(nodes: &[u16]) -> String {
    nodes.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_expected_nodes_tolerates_blanks_and_dupes_rejects_garbage() {
        assert_eq!(parse_expected_nodes("10, 12,,12"), Ok(vec![10, 12]));
        assert_eq!(parse_expected_nodes("12 10"), Ok(vec![10, 12]));
        assert_eq!(parse_expected_nodes(""), Ok(vec![]));
        assert_eq!(parse_expected_nodes("  "), Ok(vec![]));
        let err = parse_expected_nodes("10 x").unwrap_err();
        assert!(err.contains("x"), "{err}");
        assert!(parse_expected_nodes("70000").is_err());
    }

    #[test]
    fn load_prefers_saved_over_args() {
        let buffer = crate::punch_buffer::PunchBuffer::open(":memory:").unwrap();
        let from_args = load(&buffer, "10,11", Some(5));
        assert_eq!(from_args, OperatorSettings { expected_nodes: vec![10, 11], test_card_id: Some(5) });
        buffer.set_setting(KEY_EXPECTED_NODES, "12").unwrap();
        buffer.set_setting(KEY_TEST_CARD_ID, "").unwrap();
        assert_eq!(load(&buffer, "10,11", Some(5)), OperatorSettings { expected_nodes: vec![12], test_card_id: None });
    }

    #[test]
    fn saved_competition_id_wins_over_args() {
        let buffer = crate::punch_buffer::PunchBuffer::open(":memory:").unwrap();
        assert_eq!(initial_competition_id(&buffer, "evt"), "evt");
        buffer.set_setting(KEY_COMPETITION_ID, "10").unwrap();
        assert_eq!(initial_competition_id(&buffer, "evt"), "10");
    }

    #[test]
    fn parse_test_card_empty_is_none() {
        assert_eq!(parse_test_card(""), Ok(None));
        assert_eq!(parse_test_card(" 511764 "), Ok(Some(511764)));
        assert!(parse_test_card("abc").is_err());
    }
}
