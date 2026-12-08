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
/// The base station's own transmit power (dBm), changeable while running.
pub const KEY_BASE_TX_POWER: &str = "base_tx_power_dbm";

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
    /// This base station's transmit power in dBm (2–20): saved value, else
    /// LORA_POWER.
    pub base_tx_power_dbm: u8,
}

/// A base transmit power from a form or the saved setting: 2–20 dBm (what
/// the SX127x's PA_BOOST path does).
pub fn parse_base_power(s: &str) -> Result<u8, String> {
    match s.trim().parse::<u8>() {
        Ok(p) if (2..=20).contains(&p) => Ok(p),
        _ => Err(format!("transmit power must be 2-20 dBm: {}", s.trim())),
    }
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
pub fn load(
    buffer: &crate::punch_buffer::PunchBuffer, args_expected: &str, args_test_card: Option<u32>, args_power: u8,
) -> OperatorSettings {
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
    let base_tx_power_dbm = saved(KEY_BASE_TX_POWER).and_then(|v| parse_base_power(&v).ok()).unwrap_or(args_power);
    OperatorSettings { expected_nodes, test_card_id, base_tx_power_dbm }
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
        let from_args = load(&buffer, "10,11", Some(5), 10);
        assert_eq!(from_args, OperatorSettings { expected_nodes: vec![10, 11], test_card_id: Some(5), base_tx_power_dbm: 10 });
        buffer.set_setting(KEY_EXPECTED_NODES, "12").unwrap();
        buffer.set_setting(KEY_TEST_CARD_ID, "").unwrap();
        buffer.set_setting(KEY_BASE_TX_POWER, "14").unwrap();
        assert_eq!(
            load(&buffer, "10,11", Some(5), 10),
            OperatorSettings { expected_nodes: vec![12], test_card_id: None, base_tx_power_dbm: 14 }
        );
    }

    #[test]
    fn base_power_must_be_2_to_20() {
        assert_eq!(parse_base_power("14"), Ok(14));
        assert_eq!(parse_base_power(" 2 "), Ok(2));
        for bad in ["1", "21", "x", "", "-3"] {
            assert!(parse_base_power(bad).is_err(), "{bad}");
        }
        let buffer = crate::punch_buffer::PunchBuffer::open(":memory:").unwrap();
        buffer.set_setting(KEY_BASE_TX_POWER, "99").unwrap();
        assert_eq!(load(&buffer, "", None, 10).base_tx_power_dbm, 10, "an invalid saved value falls back to LORA_POWER");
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
