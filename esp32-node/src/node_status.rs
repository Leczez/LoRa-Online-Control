//! Pure node-status logic (no ESP-IDF, host-tested): base reachability from
//! beacons, the USB role at boot on the pcb-v1 board, power-module sensor
//! conversions, and the OLED status lines. See
//! docs/superpowers/specs/2026-12-06-pcb-board-support-design.md.

// The USB role, sensor conversions and OLED lines are only used by pcb-v1.
#![cfg_attr(feature = "board-proto", allow(dead_code))]

/// When the base station was last heard (beacon or any frame from it) and
/// how strong — times in ms since boot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BaseLink {
    pub last_heard: Option<u64>,
    pub rssi: Option<i16>,
}

/// Heard within this long = reachable (3 missed one-minute beacons).
pub const REACHABLE_MS: u64 = 180_000;

impl BaseLink {
    pub fn heard(&mut self, now_ms: u64, rssi: Option<i16>) {
        self.last_heard = Some(now_ms);
        if rssi.is_some() {
            self.rssi = rssi;
        }
    }

    pub fn reachable(&self, now_ms: u64) -> bool {
        self.last_heard.is_some_and(|t| now_ms.saturating_sub(t) <= REACHABLE_MS)
    }
}

/// What the native USB port does at boot on the pcb-v1 board.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbRole {
    /// A PC supplies VBUS: stay a USB device, never switch VBUS on.
    Device,
    /// No VBUS: power the SI master and become USB host.
    Host,
}

pub fn usb_role(vbus_present: bool) -> UsbRole {
    if vbus_present {
        UsbRole::Device
    } else {
        UsbRole::Host
    }
}

/// How long VBUS_DET is watched at boot before deciding "a PC is on USB":
/// after a warm restart (OTA, reboot, watchdog) USB VBUS still carries the
/// node's own leftover charge (C6 through R7+R8, τ ≈ 2.5 s), which reads
/// high for ~3 s; a PC's VBUS stays high.
pub const VBUS_DEBOUNCE_MS: u64 = 4_000;

/// The boot decision from VBUS_DET samples taken over VBUS_DEBOUNCE_MS:
/// a PC only if VBUS was high in every sample.
pub fn usb_role_from_samples(vbus_high: &[bool]) -> UsbRole {
    usb_role(!vbus_high.is_empty() && vbus_high.iter().all(|h| *h))
}

/// After an overcurrent switched our VBUS off, VBUS still present means
/// someone else (a PC) supplies it: never switch ours back on then.
pub fn may_retry_vbus(vbus_det_high: bool) -> bool {
    usb_role(vbus_det_high) == UsbRole::Host
}

/// MAX17048 SOC register → whole percent (high byte; low byte is 1/256 %).
pub fn max17048_soc_pct(raw: u16) -> u8 {
    ((raw >> 8) as u8).min(100)
}

/// MAX17048 VCELL register → mV (78.125 µV per LSB).
pub fn max17048_vcell_mv(raw: u16) -> u16 {
    ((raw as u32 * 78_125) / 1_000_000) as u16
}

/// TMP1075 temperature register → whole °C (12-bit, left-aligned,
/// 0.0625 °C per LSB), rounded to nearest.
pub fn tmp1075_c(raw: u16) -> i8 {
    let sixteenths = (raw as i16 >> 4) as i32;
    ((sixteenths * 10 + if sixteenths >= 0 { 80 } else { -80 }) / 160) as i8
}

/// Everything the OLED shows.
#[derive(Debug, Clone)]
pub struct StatusView {
    pub addr: u16,
    pub battery_pct: Option<u8>,
    pub si_connected: bool,
    pub base: BaseLink,
    pub now_ms: u64,
    /// How far the SI master's clock is off (s), when measured.
    pub si_clock_offset_s: Option<i32>,
    /// Seconds left of the Bluetooth setup window, while it's open.
    pub bt_left_s: Option<u64>,
}

/// Same as si_clock::WARN_OFFSET_S (this file is host-tested on its own).
const SI_CLOCK_WARN_S: i32 = 120;

/// "+3h12m", "-2h", "-5m" — short enough for the 128-px OLED.
fn short_offset(s: i32) -> String {
    let sign = if s < 0 { '-' } else { '+' };
    let m = (s.unsigned_abs() + 30) / 60;
    match (m / 60, m % 60) {
        (0, m) => format!("{sign}{m}m"),
        (h, 0) => format!("{sign}{h}h"),
        (h, m) => format!("{sign}{h}h{m}m"),
    }
}

fn age(ms: u64) -> String {
    let s = ms / 1000;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else {
        format!("{}h", s / 3600)
    }
}

/// The five OLED lines.
/// What a gateway shows on the OLED.
pub struct GatewayView {
    pub addr: u16,
    pub battery_pct: Option<u8>,
    pub wifi: bool,
    /// The last sync with the server succeeded.
    pub server_ok: bool,
    /// Punches waiting for the server.
    pub queued: usize,
    /// Seconds left of the Bluetooth setup window, while it's open.
    pub bt_left_s: Option<u64>,
}

pub fn gateway_lines(v: &GatewayView) -> [String; 5] {
    [
        format!("GW {}", v.addr),
        v.battery_pct.map_or("Batt --".to_string(), |p| format!("Batt {p}%")),
        if v.wifi { "WiFi ok" } else { "WiFi --" }.to_string(),
        if v.server_ok { "Srv ok" } else { "Srv --" }.to_string(),
        match v.bt_left_s {
            Some(s) => format!("BT setup {}:{:02}", s / 60, s % 60),
            None => format!("Queue {}", v.queued),
        },
    ]
}

pub fn oled_lines(v: &StatusView) -> [String; 5] {
    let base = match v.base.last_heard {
        None => "Base not heard".to_string(),
        Some(t) => {
            let ago = age(v.now_ms.saturating_sub(t));
            if v.base.reachable(v.now_ms) {
                format!("Base OK {ago}")
            } else {
                format!("Base lost {ago}")
            }
        }
    };
    [
        format!("Node {}", v.addr),
        v.battery_pct.map_or("Batt --".to_string(), |p| format!("Batt {p}%")),
        match (v.si_connected, v.si_clock_offset_s) {
            (false, _) => "SI   not connected".to_string(),
            (true, Some(o)) if o.abs() > SI_CLOCK_WARN_S => format!("SI   clock {}", short_offset(o)),
            (true, _) => "SI   connected".to_string(),
        },
        base,
        match v.bt_left_s {
            Some(s) => format!("BT setup {}:{:02}", s / 60, s % 60),
            None => v.base.rssi.map_or("Sig --".to_string(), |r| format!("Sig {r} dBm")),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(battery_pct: Option<u8>, si: bool, base: BaseLink, now_ms: u64) -> StatusView {
        StatusView { addr: 10, battery_pct, si_connected: si, base, now_ms, si_clock_offset_s: None, bt_left_s: None }
    }

    #[test]
    fn oled_si_clock_line() {
        let mut v = view(None, true, BaseLink::default(), 0);
        v.si_clock_offset_s = Some(11_520);
        assert_eq!(oled_lines(&v)[2], "SI   clock +3h12m");
        v.si_clock_offset_s = Some(-7_200);
        assert_eq!(oled_lines(&v)[2], "SI   clock -2h");
        v.si_clock_offset_s = Some(-300);
        assert_eq!(oled_lines(&v)[2], "SI   clock -5m");
        v.si_clock_offset_s = Some(30);
        assert_eq!(oled_lines(&v)[2], "SI   connected", "within 120 s is in sync");
        v.si_connected = false;
        v.si_clock_offset_s = Some(11_520);
        assert_eq!(oled_lines(&v)[2], "SI   not connected");
    }

    #[test]
    fn usb_role_never_powers_a_pc() {
        assert_eq!(usb_role(true), UsbRole::Device);
        assert_eq!(usb_role(false), UsbRole::Host);
    }

    #[test]
    fn pc_only_when_vbus_stays_up() {
        // Leftover charge on USB VBUS after a warm restart fades within ~3 s;
        // a PC's VBUS stays. Only VBUS high for the whole window means a PC.
        assert_eq!(usb_role_from_samples(&[true; 40]), UsbRole::Device);
        let mut fading = [true; 40];
        fading[31] = false;
        assert_eq!(usb_role_from_samples(&fading), UsbRole::Host);
        assert_eq!(usb_role_from_samples(&[false]), UsbRole::Host);
        assert_eq!(usb_role_from_samples(&[]), UsbRole::Host);
    }

    #[test]
    fn overcurrent_retry_never_powers_a_pc() {
        assert!(may_retry_vbus(false));
        assert!(!may_retry_vbus(true), "VBUS present while ours is off = a PC: stay off");
    }

    #[test]
    fn max17048_conversions() {
        assert_eq!(max17048_soc_pct(0x5380), 83);
        assert_eq!(max17048_soc_pct(0x6500), 100);
        assert_eq!(max17048_vcell_mv(0xC800), 4000);
    }

    #[test]
    fn tmp1075_conversion() {
        assert_eq!(tmp1075_c(0x1900), 25);
        assert_eq!(tmp1075_c(0xE700), -25);
        assert_eq!(tmp1075_c(0x0080), 1); // 0.5 °C rounds up
    }

    #[test]
    fn base_reachable_for_three_minutes() {
        let mut b = BaseLink::default();
        assert!(!b.reachable(0));
        b.heard(0, Some(-85));
        assert!(b.reachable(180_000));
        assert!(!b.reachable(180_001));
        b.heard(200_000, None);
        assert_eq!(b.rssi, Some(-85), "a frame without RSSI keeps the last reading");
    }

    #[test]
    fn node_shows_the_bluetooth_window() {
        let mut v = view(Some(83), true, BaseLink::default(), 0);
        v.bt_left_s = Some(65);
        assert_eq!(oled_lines(&v)[4], "BT setup 1:05");
        v.bt_left_s = None;
        assert_eq!(oled_lines(&v)[4], "Sig --");
    }

    #[test]
    fn gateway_oled_lines() {
        let v = GatewayView { addr: 1, battery_pct: Some(83), wifi: true, server_ok: true, queued: 3, bt_left_s: None };
        assert_eq!(gateway_lines(&v), ["GW 1", "Batt 83%", "WiFi ok", "Srv ok", "Queue 3"].map(String::from));
        let v = GatewayView { addr: 1, battery_pct: None, wifi: false, server_ok: false, queued: 0, bt_left_s: Some(105) };
        assert_eq!(gateway_lines(&v), ["GW 1", "Batt --", "WiFi --", "Srv --", "BT setup 1:45"].map(String::from));
    }

    #[test]
    fn oled_lines_all_known() {
        let mut b = BaseLink::default();
        b.heard(1_000, Some(-85));
        assert_eq!(
            oled_lines(&view(Some(83), true, b, 13_000)),
            ["Node 10", "Batt 83%", "SI   connected", "Base OK 12s", "Sig -85 dBm"].map(String::from)
        );
    }

    #[test]
    fn oled_lines_nothing_known() {
        assert_eq!(
            oled_lines(&view(None, false, BaseLink::default(), 5_000)),
            ["Node 10", "Batt --", "SI   not connected", "Base not heard", "Sig --"].map(String::from)
        );
    }

    #[test]
    fn oled_lines_base_lost_and_ages() {
        let mut b = BaseLink::default();
        b.heard(0, Some(-101));
        assert_eq!(oled_lines(&view(Some(50), true, b.clone(), 300_000))[3], "Base lost 5m");
        assert_eq!(oled_lines(&view(Some(50), true, b, 7_200_000))[3], "Base lost 2h");
    }
}
