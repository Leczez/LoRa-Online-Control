use anyhow::{Context, Result};
use sx127x::ReceivedPacket;
use std::io::IsTerminal;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::protocol::{Frame, Setting};
use crate::Args;

/// The current competition's ID (see Args::competition_id), shared between
/// the pusher thread (reads it fresh on every push) and the web dashboard
/// (POST /setcompetitionid writes it, GET /status.json reads it) — plain
/// `Arc<Mutex<String>>` rather than routing through the daemon's command
/// channel like most other runtime settings, since nothing in
/// run_daemon_loop's own radio-side logic needs to know it at all; this is
/// purely an HTTP-push-to-roc-server concern.
pub type SharedCompetitionId = Arc<Mutex<String>>;

// ── Delay ─────────────────────────────────────────────────────────────────────

struct StdDelay;

impl embedded_hal::delay::DelayNs for StdDelay {
    fn delay_ns(&mut self, ns: u32) {
        std::thread::sleep(std::time::Duration::from_nanos(ns as u64));
    }
}

// ── Radio trait ───────────────────────────────────────────────────────────────

/// Out-of-band activity the daemon logs (via log_event, into daemon_state)
/// that isn't an incoming radio packet (its own outgoing heartbeats/sends,
/// or errors) — lora-tui's HttpRadio reconstructs these from the polled
/// packet log. Real radio backends have nothing to report here.
#[derive(Debug, PartialEq)]
pub enum StatusEvent {
    Heartbeat { dest: u16 },
    Tx { dest: u16, payload: String },
    Err(String),
    /// A command this daemon originated was confirmed applied by its target.
    CmdOk { target: u16, setting: Setting },
    /// A command this daemon originated got no ack after retrying.
    CmdErr { target: u16, setting: Setting },
    /// A heartbeat was received from another node — the node-health source
    /// for lora-tui's node table (see app.rs), same data daemon_state.rs
    /// tracks for the web dashboard. `si_present` is `None` when the sender
    /// didn't report it (see Heartbeat's own doc comment).
    HeartbeatRx { node: u16, battery: Option<(u8, u16)>, si_present: Option<bool> },
    /// Confirms a TESTPUNCH this client (or another attached client) sent
    /// was actually recorded.
    TestPunchOk { card_id: u32, station: u8, time_s: u32 },
    /// A punch this daemon originated (locally, or as an attached client's
    /// TESTPUNCH) was acked by `acked_by` — the node that actually received
    /// and buffered it, not necessarily its final consumer if there's
    /// further relaying upstream of that.
    PunchAckOk { card_id: u32, acked_by: u16 },
    /// This daemon received and applied a Command from `commander` — the
    /// receiving side of a command exchange, distinct from CmdOk (the
    /// originating side, once its own command gets acked back).
    CmdApplied { commander: u16, setting: Setting },
    /// This daemon consumed a punch addressed to it, from `origin` — the
    /// node-health source for lora-tui's/the web dashboard's per-node punch
    /// count (see daemon_state::NodeStatus::punch_count's doc comment on
    /// why this counts packets, not individual station taps).
    PunchRx { origin: u16, card_id: u32 },
    /// A node reported its firmware version — either its unprompted boot
    /// announcement, or a reply to a QUERYVERSION this session (or another
    /// attached client) issued. Same event either way; lora-tui doesn't
    /// need to know which prompted it, just the current value to show in
    /// the node table.
    VersionRx { origin: u16, version: String },
}

pub trait Radio: Send {
    fn send(&mut self, dest: u16, payload: &[u8]) -> Result<()>;
    fn receive(&mut self) -> Result<Option<ReceivedPacket>>;

    /// Periodic hardware self-check, run by `run_daemon_loop` every
    /// `RADIO_CHECK_INTERVAL`. `Ok(None)`: healthy, or nothing to check
    /// (the default — e.g. HttpRadio has no hardware of its own).
    /// `Ok(Some(problem))`: the radio had lost its settings and was
    /// re-initialized; `problem` describes what was wrong.
    fn check_and_recover(&mut self) -> Result<Option<String>> {
        Ok(None)
    }

    /// Changes the transmit power while running (the radio is reconfigured
    /// with everything else unchanged). Default: not supported.
    fn set_tx_power(&mut self, _dbm: i8) -> Result<()> {
        Err(anyhow::anyhow!("this radio can't change its transmit power"))
    }

    /// Sends a synthetic test punch through the real buffer/send/ack
    /// pipeline (see the TESTPUNCH command in run_daemon_loop, reachable via
    /// POST /testpunch — web.rs — and unsent_local's doc comment in
    /// punch_buffer.rs). Only meaningful when attached to a running daemon
    /// (HttpRadio) — a direct-hardware session has no punch buffer of its
    /// own to inject into.
    fn send_test_punch(&mut self, _card_id: u32, _station: u8, _time_s: u32) -> Result<()> {
        anyhow::bail!("test punch requires attaching to a running daemon (see lora-tui) — not available in direct hardware mode")
    }

    /// Changes the competition ID the daemon's pusher thread sends with
    /// every future punch push (see backend::SharedCompetitionId and
    /// pusher.rs) — takes effect immediately, no restart needed. Same
    /// "needs an attached daemon" restriction as send_test_punch: a
    /// direct-hardware session has no pusher thread/roc-server relationship
    /// at all to change this for.
    fn set_competition_id(&mut self, _id: &str) -> Result<()> {
        anyhow::bail!("setting competition id requires attaching to a running daemon (see lora-tui) — not available in direct hardware mode")
    }

    fn set_dest(&mut self, _dest: u16) -> Result<()> { Ok(()) }
    fn poll_status(&mut self) -> Vec<StatusEvent> { Vec::new() }

    /// The attached lora-server's latest `/status.json` and when it was
    /// fetched (kept, with its old time, while lora-server isn't answering).
    /// None for direct radio backends, which have no lora-server.
    fn snapshot(&self) -> Option<(serde_json::Value, Instant)> { None }

    /// POSTs a form to one of lora-server's routes (e.g. /settestcard) and
    /// returns its reply, or an error carrying lora-server's message.
    fn post_form(&self, route: &str, _form: &[(&str, &str)]) -> Result<String> {
        Err(anyhow::anyhow!("{} needs lora-tui attached to lora-server", route))
    }

    /// Ask the node at `target` to change its heartbeat interval, as
    /// `commander` (this node's own address). Direct hardware backends send
    /// this as a single, untracked frame — a human watching the TUI can
    /// retry manually if no ack shows up. The daemon's HttpRadio instead
    /// hands this off to the daemon itself (POST /cmd — web.rs), which owns
    /// retry-with-ack tracking (see run_daemon_loop).
    fn send_command(&mut self, commander: u16, target: u16, heartbeat_interval_secs: u32) -> Result<()> {
        let frame = Frame::Command { target, commander, setting: Setting::HeartbeatIntervalSecs(heartbeat_interval_secs) };
        self.send(target, frame.encode().as_bytes())
    }

    /// Ask the node at `target` to report its firmware version. Same
    /// direct-hardware-vs-daemon split as send_command: this default impl
    /// (fire-and-forget, no retry tracking — see the QUERYVERSION handling
    /// in run_daemon_loop for why) is what a direct-hardware session uses;
    /// the daemon's HttpRadio hands it off to the daemon itself instead
    /// (POST /queryversion — web.rs).
    fn query_version(&mut self, target: u16) -> Result<()> {
        let frame = Frame::VersionQuery { target };
        self.send(target, frame.encode().as_bytes())
    }

    /// Generic counterpart to send_command for any `Setting` (see
    /// protocol.rs's module doc comment for which settings this is
    /// actually for — the settings-mode-gated ones — and why). Same
    /// direct-hardware-vs-daemon split: this default impl is fire-and-forget
    /// (a direct-hardware session has no retry-tracked pending_commands of
    /// its own — see run_daemon_loop); the daemon's HttpRadio hands it off
    /// to the daemon itself instead (POST /setcfg — web.rs), which owns
    /// retry-with-ack tracking the same way it already does for CMD.
    fn send_setting(&mut self, commander: u16, target: u16, setting: Setting) -> Result<()> {
        let frame = Frame::Command { target, commander, setting };
        self.send(target, frame.encode().as_bytes())
    }
}

// ── Config builder ────────────────────────────────────────────────────────────

/// `--freq` is decimal MHz (e.g. 433.92); rounded to the nearest Hz so
/// float noise like 433.92 * 1e6 = 433919999.99… doesn't truncate.
fn mhz_to_hz(mhz: f64) -> Result<u32> {
    if !mhz.is_finite() || mhz <= 0.0 || mhz * 1e6 > u32::MAX as f64 {
        anyhow::bail!("invalid frequency {}MHz", mhz);
    }
    Ok((mhz * 1e6).round() as u32)
}

fn build_sx127x_config(args: &Args) -> Result<sx127x::Config> {
    use sx127x::{Bandwidth, CodingRate};

    let bandwidth = Bandwidth::from_hz(args.bw_hz)
        .ok_or_else(|| anyhow::anyhow!("unsupported bandwidth {}Hz", args.bw_hz))?;
    let coding_rate = CodingRate::from_denominator(args.cr)
        .ok_or_else(|| anyhow::anyhow!("unsupported coding rate 4/{} — use 5, 6, 7, or 8", args.cr))?;
    if !(7..=12).contains(&args.sf) {
        anyhow::bail!("unsupported spreading factor {} — use 7-12", args.sf);
    }

    Ok(sx127x::Config {
        freq_hz: mhz_to_hz(args.freq)?,
        addr: args.addr,
        spreading_factor: args.sf,
        bandwidth,
        coding_rate,
        sync_word: args.sync_word,
        preamble_len: 8,
        tx_power_dbm: args.power as i8,
        crc_on: true,
    })
}

// sx127x::Sx127xSpi is foreign but Radio is our own trait, so implementing
// it directly is fine — no orphan-rule newtype wrapper needed (that was only
// ever required to avoid overlapping with sx126x's now-removed blanket impl).
impl<SPI, RESET, DELAY, DIO0> Radio for sx127x::Sx127xSpi<SPI, RESET, DELAY, DIO0>
where
    SPI: embedded_hal::spi::SpiDevice + Send,
    RESET: embedded_hal::digital::OutputPin + Send,
    DELAY: embedded_hal::delay::DelayNs + Send,
    DIO0: embedded_hal::digital::InputPin + Send,
{
    fn send(&mut self, dest: u16, payload: &[u8]) -> Result<()> {
        sx127x::LoraRadio::send(self, dest, payload).map_err(|e| anyhow::anyhow!("{}", e))
    }
    fn receive(&mut self) -> Result<Option<ReceivedPacket>> {
        sx127x::LoraRadio::receive(self).map_err(|e| anyhow::anyhow!("{}", e))
    }
    /// Catches the silent failure seen 2026-11-19: reception stopped for
    /// three hours with nothing logged, and a service restart (which
    /// re-runs configure()) fixed it at once — consistent with the module
    /// resetting to power-on defaults while receive() kept it in RX on the
    /// wrong settings. See Sx127xSpi::verify_config.
    fn set_tx_power(&mut self, dbm: i8) -> Result<()> {
        let config = sx127x::Config { tx_power_dbm: dbm, ..self.config().clone() };
        sx127x::LoraRadio::configure(self, &config).map_err(|e| anyhow::anyhow!("{}", e))
    }
    fn check_and_recover(&mut self) -> Result<Option<String>> {
        match self.verify_config().map_err(|e| anyhow::anyhow!("{}", e))? {
            None => Ok(None),
            Some(mismatch) => {
                self.reconfigure().map_err(|e| anyhow::anyhow!("re-init after {} failed: {}", mismatch, e))?;
                Ok(Some(mismatch.to_string()))
            }
        }
    }
}

// ── Entry point ───────────────────────────────────────────────────────────────

pub fn run(args: Args) -> Result<()> {
    run_spi(args)
}

struct RppalPin(rppal::gpio::OutputPin);

impl embedded_hal::digital::ErrorType for RppalPin {
    type Error = std::convert::Infallible;
}
impl embedded_hal::digital::OutputPin for RppalPin {
    fn set_high(&mut self) -> Result<(), Self::Error> { self.0.set_high(); Ok(()) }
    fn set_low(&mut self) -> Result<(), Self::Error> { self.0.set_low(); Ok(()) }
}

/// Wraps the module's DIO0 pin for --dio0-pin: sx127x polls this directly
/// (a plain GPIO read) instead of IRQ_FLAGS over SPI when waiting for
/// TX/CAD completion — see sx127x::Sx127xSpi::new_with_dio0.
struct RppalInputPin(rppal::gpio::InputPin);

impl embedded_hal::digital::ErrorType for RppalInputPin {
    type Error = std::convert::Infallible;
}
impl embedded_hal::digital::InputPin for RppalInputPin {
    fn is_high(&mut self) -> Result<bool, Self::Error> { Ok(self.0.is_high()) }
    fn is_low(&mut self) -> Result<bool, Self::Error> { Ok(self.0.is_low()) }
}

fn run_spi(args: Args) -> Result<()> {
    use rppal::gpio::Gpio;
    use rppal::spi::{Bus, Mode, SimpleHalSpiDevice, SlaveSelect, Spi};

    // Spawned before any radio hardware is touched, not after — a daemon
    // stuck retrying "SPI module not responding" forever used to be
    // indistinguishable from outside from the process not running at all,
    // since /health wasn't even listening yet during that window.
    let radio_ready: crate::web::RadioReady = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let config = build_sx127x_config(&args)?;
    let si_rx = crate::sportident::spawn_si_worker();

    // Boxed to Box<dyn Radio> right here: the DIO0 and no-DIO0 paths build
    // genuinely different concrete Sx127xSpi<..., DIO0> types, which can't
    // both be the return type of one closure without unifying them behind
    // a trait object.
    let build_driver = || -> Result<Box<dyn Radio>> {
        let spi = Spi::new(Bus::Spi0, SlaveSelect::Ss0, 1_000_000, Mode::Mode0)
            .map_err(|e| anyhow::anyhow!("SPI open failed: {}", e))?;
        let spi_device = SimpleHalSpiDevice::new(spi);
        let gpio = Gpio::new()?;
        let reset = RppalPin(gpio.get(args.reset_pin)?.into_output_high());

        if let Some(dio0_pin) = args.dio0_pin {
            let dio0 = RppalInputPin(gpio.get(dio0_pin)?.into_input());
            let mut driver = sx127x::Sx127xSpi::new_with_dio0(spi_device, reset, StdDelay, dio0);
            sx127x::LoraRadio::configure(&mut driver, &config).map_err(|e| anyhow::anyhow!("{}", e))?;
            Ok(Box::new(driver))
        } else {
            let mut driver = sx127x::Sx127xSpi::new(spi_device, reset, StdDelay);
            sx127x::LoraRadio::configure(&mut driver, &config).map_err(|e| anyhow::anyhow!("{}", e))?;
            Ok(Box::new(driver))
        }
    };

    if std::io::stdout().is_terminal() {
        let driver = build_driver()?;
        radio_ready.store(true, std::sync::atomic::Ordering::SeqCst);
        let port_info = format!(
            "SPI0 CE0  freq: {}Hz  sf: {}  bw: {}Hz{}",
            config.freq_hz, config.spreading_factor, config.bandwidth.hz(),
            if args.dio0_pin.is_some() { "  dio0: wired" } else { "" }
        );
        return crate::ui::run_app(port_info, args.addr, 0xFFFF, driver, args.heartbeat_interval, si_rx);
    }

    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<String>();
    let state = crate::daemon_state::new_shared();
    let competition_id: SharedCompetitionId = Arc::new(Mutex::new(args.competition_id.clone()));
    let store = open_store(&args, &competition_id)?;
    let settings: crate::settings::SharedSettings = Arc::new(Mutex::new(crate::settings::load(
        &store, &args.expected_nodes, args.test_card_id, args.power,
    )));
    crate::web::spawn_servers(
        args.listen.clone(),
        Some(args.legacy_listen.clone()).filter(|l| !l.trim().is_empty()),
        crate::web::WebContext {
            own_addr: args.addr,
            state: Arc::clone(&state),
            radio_ready: Arc::clone(&radio_ready),
            cmd_tx,
            competition_id: Arc::clone(&competition_id),
            store: Some(Arc::clone(&store)),
            activity: crate::meos::activity::new_shared(),
            thresholds: args.monitor.thresholds(),
            heartbeat_interval_secs: args.heartbeat_interval,
            settings: Arc::clone(&settings),
            thermal_path: Some(std::path::PathBuf::from("/sys/class/thermal/thermal_zone0/temp")),
            firmware_dir: Some(std::path::PathBuf::from(&args.firmware_dir)),
        },
    )?;

    let mut radio: Box<dyn Radio> = loop {
        match build_driver() {
            Ok(driver) => {
                radio_ready.store(true, std::sync::atomic::Ordering::SeqCst);
                log::info!("SX1276 module ready on SPI0 CE0{}", if args.dio0_pin.is_some() { " (DIO0 wired)" } else { "" });
                break driver;
            }
            Err(e) => {
                log::warn!("SPI module not responding ({}), retrying in 5s", e);
                std::thread::sleep(Duration::from_secs(5));
            }
        }
    };

    // A transmit power changed from the page or lora-tui (saved) wins over
    // LORA_POWER, which the radio was configured with.
    let power = settings.lock().unwrap().base_tx_power_dbm;
    if power != args.power {
        match radio.set_tx_power(power as i8) {
            Ok(()) => log::info!("transmit power {power} dBm (saved setting)"),
            Err(e) => log::error!("couldn't apply the saved transmit power {power} dBm: {e}"),
        }
    }

    run_daemon_loop(
        DaemonIdentity { own_addr: args.addr, beacon_interval: args.beacon_interval },
        cmd_rx, radio, si_rx, store, competition_id, state,
    )
}

// ── Daemon loop ─────────────────────────────────────────────────────────────

/// Local time of day in seconds — the SI time base test punches use.
fn local_seconds_since_midnight() -> u32 {
    use chrono::Timelike;
    chrono::Local::now().num_seconds_from_midnight()
}

/// Records `msg` in the packet log the web dashboard (and lora-tui, via
/// HttpRadio's polling of GET /status.json) reads — the daemon's only event
/// sink now that lora-tui attaches over HTTP instead of a Unix socket.
fn log_event(state: &crate::daemon_state::SharedState, msg: String) {
    state.lock().unwrap().push_log(msg);
}

/// Opens the database (punches and saved settings) and sets the starting
/// competition ID: a saved one wins over LORA_COMPETITION_ID.
fn open_store(args: &Args, competition_id: &SharedCompetitionId) -> Result<Arc<crate::meos::store::Store>> {
    if let Some(parent) = std::path::Path::new(&args.db).parent() {
        std::fs::create_dir_all(parent).ok();
    }
    // First start after 0.4.x: carry its data over (refuses to start if
    // that fails, so nothing is lost silently).
    let imported = crate::import::import_legacy(
        std::path::Path::new(&args.db),
        Some(std::path::Path::new(&args.roc_import_db)),
        Some(std::path::Path::new(&args.lora_import_db)),
        &args.competition_id,
    )
    .context("importing the 0.4.x databases")?;
    if let Some(r) = imported {
        log::warn!(
            "imported 0.4.x data: {} roc-server punch(es), {} unpushed lora-server punch(es) under competition {:?}",
            r.roc_punches, r.lora_unpushed, r.competition_id
        );
        if let Some(l) = r.lora_competition_id {
            log::warn!("lora-server had competition ID {l:?}, roc-server {:?}: kept roc-server's", r.competition_id);
        }
    }
    let store = Arc::new(crate::meos::store::Store::open(&args.db)?);
    let initial = crate::settings::initial_competition_id(&store, &args.competition_id);
    log::info!("competition id {:?}", initial);
    *competition_id.lock().unwrap() = initial;
    Ok(store)
}

/// How often an un-acked command is retried, and how many attempts before
/// it's given up on. Kept short since a command's only real cost on failure
/// is airtime — unlike a punch, there's nothing to lose by retrying often.
const CMD_RETRY_INTERVAL: Duration = Duration::from_secs(5);
const CMD_MAX_ATTEMPTS: u32 = 5;
/// How long after acking `siclock=1` a node's SICLOCK result may take (SET +
/// GET TIME, each up to 1 s, then ~1.3 s on air at SF12). Until then the
/// next node waits, so the base never transmits over the report.
#[cfg(not(test))]
const SICLOCK_REPORT_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(test)]
const SICLOCK_REPORT_TIMEOUT: Duration = Duration::from_millis(400);

struct PendingCommand {
    target: u16,
    setting: Setting,
    sent_at: Instant,
    attempts: u32,
}

// Wire tag byte for the binary HB frame — see sportident.rs's TAG_PUNCH doc
// comment for the full tag registry.
const TAG_HB: u8 = 0x03;
// tag + flags + battery_pct + battery_mv(2): the part every heartbeat has.
// A list of optional fields follows (see parse_heartbeat).
const HB_LEN: usize = 5;
const HB_FLAG_BATTERY_VALID: u8 = 0b001;
const HB_FLAG_SI_KNOWN: u8 = 0b010;
const HB_FLAG_SI_CONNECTED: u8 = 0b100;
/// Optional heartbeat fields: each is `[type << 4 | length][value]`. Type 15
/// means the real type is in the next byte (room beyond 14 types).
const HB_FIELD_CHIP_TEMP: u8 = 1; // i8, °C
const HB_FIELD_BATTERY_TEMP: u8 = 2; // i8, °C
const HB_FIELD_SI_CLOCK_OFFSET: u8 = 3; // i16 BE, seconds
const HB_FIELD_EXTENDED: u8 = 15;

/// A parsed heartbeat payload — see `parse_heartbeat`'s doc comment for the
/// wire layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Heartbeat {
    battery: Option<(u8, u16)>,
    /// Whether an SI master is currently connected to the sending node —
    /// only ESP32 punch nodes report this (see esp32-node/src/main.rs's
    /// spawn_si_reader_thread); `None` means the sender didn't say, either
    /// because it's a mains-powered relay with no SI-reader concept at all
    /// (lora-server's own bare heartbeat) or older firmware.
    si_present: Option<bool>,
    /// The sending node's chip temperature in °C (ESP32 internal sensor —
    /// runs warmer than the air around it).
    chip_temp_c: Option<i8>,
    /// The battery's temperature in °C (sensor on the power module).
    battery_temp_c: Option<i8>,
    /// How far the node's SI master clock is off its (synced) clock, in
    /// seconds; only sent while known.
    si_clock_offset_s: Option<i16>,
}

/// A node's heartbeat: the 5 base bytes plus a field per known temperature.
/// Only nodes send these (esp32-node's encode_heartbeat must produce the
/// same bytes); lora-server's own heartbeat is the 5-byte base, so this is
/// the reference encoder for tests.
#[cfg(test)]
fn encode_node_heartbeat(
    battery: Option<(u8, u16)>, si_present: Option<bool>, chip_temp_c: Option<i8>, battery_temp_c: Option<i8>,
) -> Vec<u8> {
    let mut hb = encode_heartbeat(battery, si_present);
    for (field, value) in [(HB_FIELD_CHIP_TEMP, chip_temp_c), (HB_FIELD_BATTERY_TEMP, battery_temp_c)] {
        if let Some(v) = value {
            hb.extend_from_slice(&[field << 4 | 1, v as u8]);
        }
    }
    hb
}

/// Binary wire format: `[tag:1][flags:1][battery_pct:1][battery_mv:2]`
/// (big-endian), always exactly `HB_LEN` bytes — see
/// docs/protocols/lora_online_control_protocol.md, "Wire Format". `flags`
/// bit 0 is whether `battery_pct`/`battery_mv` are meaningful (both zeroed
/// otherwise), bit 1 is whether the sender said anything about SI-master
/// presence at all, and bit 2 (only meaningful if bit 1 is set) is that
/// presence itself. Replaces the old three-shapes text format (bare `HB`,
/// legacy `HB <pct> <mv>`, full `HB <pct-or-"-"> <mv-or-"-"> <0-or-1>`) with
/// one fixed-width shape covering every sender.
pub(crate) fn encode_heartbeat(battery: Option<(u8, u16)>, si_present: Option<bool>) -> Vec<u8> {
    let mut flags = 0u8;
    let (pct, mv) = match battery {
        Some((pct, mv)) => {
            flags |= HB_FLAG_BATTERY_VALID;
            (pct, mv)
        }
        None => (0, 0),
    };
    if let Some(si) = si_present {
        flags |= HB_FLAG_SI_KNOWN;
        if si {
            flags |= HB_FLAG_SI_CONNECTED;
        }
    }
    let mv_bytes = mv.to_be_bytes();
    vec![TAG_HB, flags, pct, mv_bytes[0], mv_bytes[1]]
}

/// Parses a heartbeat: the tag and the 5 base bytes are required, then any
/// number of fields `[type << 4 | length][value…]`. Each field carries its
/// own length, so an unknown type is simply skipped and newer nodes can add
/// fields without breaking this version; a known type with an unexpected
/// length is ignored rather than misread, and a field cut off by the end of
/// the packet is dropped. Corruption itself is caught by the radio's CRC.
fn parse_heartbeat(bytes: &[u8]) -> Option<Heartbeat> {
    if bytes.len() < HB_LEN || bytes[0] != TAG_HB {
        return None;
    }
    let flags = bytes[1];
    let battery = (flags & HB_FLAG_BATTERY_VALID != 0)
        .then(|| (bytes[2], u16::from_be_bytes([bytes[3], bytes[4]])));
    let si_present = (flags & HB_FLAG_SI_KNOWN != 0).then_some(flags & HB_FLAG_SI_CONNECTED != 0);
    let mut hb = Heartbeat { battery, si_present, chip_temp_c: None, battery_temp_c: None, si_clock_offset_s: None };
    let mut rest = &bytes[HB_LEN..];
    while let Some((&header, after)) = rest.split_first() {
        let (mut field, len) = (header >> 4, (header & 0x0F) as usize);
        let mut after = after;
        if field == HB_FIELD_EXTENDED {
            let Some((&ext, a)) = after.split_first() else { break };
            field = ext;
            after = a;
        }
        let Some(value) = after.get(..len) else { break };
        match (field, value) {
            (HB_FIELD_CHIP_TEMP, [t]) => hb.chip_temp_c = Some(*t as i8),
            (HB_FIELD_BATTERY_TEMP, [t]) => hb.battery_temp_c = Some(*t as i8),
            (HB_FIELD_SI_CLOCK_OFFSET, [hi, lo]) => hb.si_clock_offset_s = Some(i16::from_be_bytes([*hi, *lo])),
            _ => {} // unknown type, or an unexpected length: skip it
        }
        rest = &after[len..];
    }
    Some(hb)
}

/// Decodes a binary hot-path payload (PUNCH/PUNCH_ACK/HB) into a
/// human-readable description for logging. The wire format itself is
/// packed binary for airtime efficiency (see docs/protocols/
/// lora_online_control_protocol.md, "Wire Format"), but every log line —
/// journal output and the dashboard/lora-tui traffic log alike — should
/// stay exactly as readable as it was back when these frames were plain
/// text. Falls back to a byte count for anything that doesn't decode as one
/// of the three known shapes, which should only happen for genuinely
/// foreign or corrupt traffic, never for a payload this daemon just built
/// itself to send.
pub(crate) fn describe_payload(bytes: &[u8]) -> String {
    if let Some((origin, dest, readout)) = crate::sportident::CardReadout::parse_payload(bytes) {
        let punches: String = readout.punches.iter()
            .map(|p| format!("{}:{}", p.station, p.time_s))
            .collect::<Vec<_>>()
            .join(",");
        return format!("PUNCH origin={} dest={} card={} [{}]", origin, dest, readout.card_id, punches);
    }
    if let Some((node, card_id)) = crate::protocol::parse_punch_ack(bytes) {
        return format!("PACK node={} card={}", node, card_id);
    }
    if let Some((unix_s, quarters)) = crate::protocol::parse_beacon(bytes) {
        let offset = chrono::FixedOffset::east_opt(quarters as i32 * 900).unwrap_or(chrono::FixedOffset::east_opt(0).unwrap());
        let local = chrono::DateTime::from_timestamp(unix_s as i64, 0).map(|t| t.with_timezone(&offset));
        return match local {
            Some(t) => format!("BEACON {}", t.format("%Y-%m-%d %H:%M:%S %:z")),
            None => "BEACON (bad time)".to_string(),
        };
    }
    if let Some(hb) = parse_heartbeat(bytes) {
        let battery = hb.battery
            .map(|(pct, mv)| format!("{}% {}mV", pct, mv))
            .unwrap_or_else(|| "no battery data".to_string());
        let si = match hb.si_present {
            Some(true) => ", SI master connected",
            Some(false) => ", SI master not connected",
            None => "",
        };
        let temps: String = [("chip", hb.chip_temp_c), ("battery", hb.battery_temp_c)]
            .iter()
            .filter_map(|(what, t)| t.map(|t| format!(", {what} {t} °C")))
            .collect();
        let si_clock = hb.si_clock_offset_s.map(|o| format!(", SI clock {o} s")).unwrap_or_default();
        return format!("HB {}{}{}{}", battery, si, temps, si_clock);
    }
    // Not one of the three binary shapes — most likely one of the plain-text
    // control frames (CMD/ACK/VQUERY/VERSION/CACK), which are valid UTF-8 by
    // construction, so show the text directly rather than a byte count.
    // Only genuinely foreign/corrupt binary ever falls through to the count.
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => format!("<{} bytes>", bytes.len()),
    }
}

/// Lowercase hex encoding — no crate pulled in just for this. Used only to
/// carry an arbitrary byte payload safely through the existing text-based
/// HTTP/`cmd_tx` control plane (`HttpRadio::send`, the `/sendbin` endpoint,
/// and the `SENDBIN` command below) without corrupting it, the way a lossy
/// UTF-8 reinterpretation of a binary PUNCH/PACK/HB payload would. Not
/// related to the actual over-the-air wire format, which stays raw bytes.
pub(crate) fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

/// Inverse of `to_hex`. `None` on odd length or a non-hex character, rather
/// than panicking on attacker- or bug-supplied input from an HTTP body.
pub(crate) fn from_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}


/// Sends one text frame straight to `to` and logs it like other sends.
fn send_text_frame(radio: &mut dyn Radio, state: &crate::daemon_state::SharedState, to: u16, payload: &str) {
    match radio.send(to, payload.as_bytes()) {
        Ok(()) => log_event(state, format!("TX {} {}", to, payload)),
        Err(e) => {
            log::error!("send to {} failed: {}", to, e);
            log_event(state, format!("ERR send: {}", e));
        }
    }
}

/// Sends a Command frame straight to `target` (a base station: no relays).
fn send_command_frame(
    radio: &mut dyn Radio, state: &crate::daemon_state::SharedState,
    target: u16, commander: u16, setting: Setting,
) {
    let frame = Frame::Command { target, commander, setting };
    let payload = frame.encode();
    match radio.send(target, payload.as_bytes()) {
        Ok(()) => {
            log::info!("CMD to {}: {}", target, payload);
            log_event(state, format!("TX {} {}", target, payload));
        }
        Err(e) => {
            log::error!("CMD send failed: {}", e);
            log_event(state, format!("ERR CMD: {}", e));
        }
    }
}


/// The daemon's own identity and starting config — as opposed to the
/// runtime handles (radio, sockets, buffers) it operates on.
struct DaemonIdentity {
    own_addr: u16,
    /// Seconds between BEACON broadcasts; 0 = off.
    beacon_interval: u64,
}

/// How often run_daemon_loop calls Radio::check_and_recover — about ten SPI
/// register reads each time, so cheap; bounds how long the radio can sit
/// deaf on lost settings before it's re-initialized.
const RADIO_CHECK_INTERVAL: Duration = Duration::from_secs(60);

fn run_daemon_loop(
    identity: DaemonIdentity,
    cmd_rx: std::sync::mpsc::Receiver<String>,
    mut radio: Box<dyn Radio>,
    si_rx: std::sync::mpsc::Receiver<crate::sportident::CardReadout>,
    store: Arc<crate::meos::store::Store>,
    competition_id: SharedCompetitionId,
    state: crate::daemon_state::SharedState,
) -> Result<()> {
    let DaemonIdentity { own_addr, beacon_interval } = identity;
    // BEACON broadcasts: nodes use them to show whether they reach this base
    // station and how strongly (≈0.6 s per minute at SF11, <1 % airtime).
    let beacon_period = (beacon_interval > 0).then(|| Duration::from_secs(beacon_interval));
    let mut last_beacon = Instant::now();
    let mut last_radio_check = Instant::now();
    // Where lora-tui's raw SEND/SENDBIN go (SET_DEST); broadcast until set.
    // Not used for routing: this is a base station, commands go straight to
    // their target.
    let mut dest: u16 = 0xFFFF;
    let mut pending_commands: Vec<PendingCommand> = Vec::new();
    // Nodes waiting for their `update=` command: sent one at a time (the
    // next once the previous one answered or gave up), so their acks and
    // first OTA reports don't collide on air.
    let mut update_queue: std::collections::VecDeque<(u16, bool)> = std::collections::VecDeque::new();
    // Nodes waiting for `siclock=1`, sent one at a time like updates.
    let mut settime_queue: std::collections::VecDeque<u16> = std::collections::VecDeque::new();
    // The node that acked `siclock=1` and whose SICLOCK report is awaited.
    let mut settime_awaiting: Option<(u16, Instant)> = None;
    // Sequence number for pings this daemon originates.
    let mut ping_seq: u16 = 0;

    loop {
        while let Ok(cmd) = cmd_rx.try_recv() {
            if let Some(n) = cmd.strip_prefix("SET_DEST ") {
                if let Ok(n) = n.trim().parse::<u16>() {
                    log::info!("dest changed to {}", n);
                    dest = n;
                }
            } else if let Some(payload) = cmd.strip_prefix("SEND ") {
                match radio.send(dest, payload.as_bytes()) {
                    Ok(()) => {
                        log::info!("TX to {}: {}", dest, payload);
                        log_event(&state, format!("TX {} {}", dest, payload));
                    }
                    Err(e) => {
                        log::error!("TX failed: {}", e);
                        log_event(&state, format!("ERR TX: {}", e));
                    }
                }
            } else if let Some(hex) = cmd.strip_prefix("SENDBIN ") {
                // Byte-safe counterpart to SEND — see HttpRadio::send and
                // web.rs's /sendbin handler for why this exists: a payload
                // relayed this way can be one of the binary hot-path frames
                // (PUNCH/PACK/HB), which plain text (SEND) can't carry
                // without corruption.
                match from_hex(hex) {
                    Some(bytes) => match radio.send(dest, &bytes) {
                        Ok(()) => {
                            log::info!("TX to {}: {}", dest, describe_payload(&bytes));
                            log_event(&state, format!("TX {} {}", dest, describe_payload(&bytes)));
                        }
                        Err(e) => {
                            log::error!("TX failed: {}", e);
                            log_event(&state, format!("ERR TX: {}", e));
                        }
                    },
                    None => log::error!("SENDBIN command had invalid hex payload"),
                }
            } else if let Some(rest) = cmd.strip_prefix("CMD ") {
                let mut parts = rest.splitn(2, ' ');
                if let (Some(target_str), Some(secs_str)) = (parts.next(), parts.next()) {
                    if let (Ok(target), Ok(secs)) = (target_str.parse::<u16>(), secs_str.parse::<u32>()) {
                        let setting = Setting::HeartbeatIntervalSecs(secs);
                        send_command_frame(radio.as_mut(), &state, target, own_addr, setting);
                        pending_commands.push(PendingCommand { target, setting, sent_at: Instant::now(), attempts: 1 });
                    }
                }
            } else if let Some(rest) = cmd.strip_prefix("SETCFG ") {
                // Generic counterpart to CMD, additive rather than a
                // replacement for it — reuses the same retry/ack tracking
                // for any Setting via Setting::parse's own key=value
                // encoding, rather than needing a hardcoded field per
                // setting the way CMD's own hb_interval shorthand is. See
                // protocol.rs's module doc comment for which settings this
                // is actually for (the settings-mode-gated ones) and why.
                let mut parts = rest.splitn(2, ' ');
                if let (Some(target_str), Some(setting_str)) = (parts.next(), parts.next()) {
                    if let (Ok(target), Some(setting)) = (target_str.parse::<u16>(), Setting::parse(setting_str)) {
                        send_command_frame(radio.as_mut(), &state, target, own_addr, setting);
                        pending_commands.push(PendingCommand { target, setting, sent_at: Instant::now(), attempts: 1 });
                    } else {
                        log::error!("SETCFG command had invalid target or setting: {:?}", rest);
                    }
                }
            } else if let Some(rest) = cmd.strip_prefix("NODETESTPUNCH ") {
                // "<addr> <station> <card>" — the web layer checks a test
                // card is set; the time is stamped here, when it's sent.
                let parts: Vec<&str> = rest.split_whitespace().collect();
                match parts.as_slice() {
                    [a, s, c] => match (a.parse::<u16>(), s.parse::<u8>(), c.parse::<u32>()) {
                        (Ok(target), Ok(station), Ok(card_id)) => {
                            let time_s = local_seconds_since_midnight();
                            let setting = Setting::TestPunch { card_id, station, time_s };
                            state.lock().unwrap().test_punch_commanded(target, card_id, station, time_s);
                            send_command_frame(radio.as_mut(), &state, target, own_addr, setting);
                            pending_commands.push(PendingCommand { target, setting, sent_at: Instant::now(), attempts: 1 });
                        }
                        _ => log::error!("NODETESTPUNCH had invalid values: {:?}", rest),
                    },
                    _ => log::error!("NODETESTPUNCH expects <addr> <station> <card>: {:?}", rest),
                }
            } else if let Some(rest) = cmd.strip_prefix("CFGQUERY ") {
                match rest.trim().parse::<u16>() {
                    Ok(target) => send_text_frame(radio.as_mut(), &state, target, &Frame::ConfigQuery { target }.encode()),
                    Err(_) => log::error!("CFGQUERY needs a node address: {:?}", rest),
                }
            } else if let Some(rest) = cmd.strip_prefix("STATQUERY ") {
                match rest.trim().parse::<u16>() {
                    Ok(target) => send_text_frame(radio.as_mut(), &state, target, &Frame::StatusQuery { target }.encode()),
                    Err(_) => log::error!("STATQUERY needs a node address: {:?}", rest),
                }
            } else if let Some(rest) = cmd.strip_prefix("PING ") {
                // "<hop>,<hop>,…": the stations after this one, target last.
                let hops: Option<Vec<u16>> = rest.trim().split(',').map(|a| a.trim().parse().ok()).collect();
                let path: Option<Vec<u16>> = hops.map(|h| std::iter::once(own_addr).chain(h).collect());
                match path.and_then(|p| Frame::parse(&Frame::Ping { seq: 0, path: p, rssis: vec![] }.encode())) {
                    Some(Frame::Ping { path, .. }) => {
                        ping_seq = ping_seq.wrapping_add(1);
                        let frame = Frame::Ping { seq: ping_seq, path: path.clone(), rssis: vec![] };
                        state.lock().unwrap().ping_sent(path.clone(), ping_seq);
                        send_text_frame(radio.as_mut(), &state, path[1], &frame.encode());
                    }
                    _ => log::error!("PING needs 1-4 hop addresses, e.g. 12 or 10,12: {:?}", rest),
                }
            } else if let Some(rest) = cmd.strip_prefix("REBOOT ") {
                match rest.trim().parse::<u16>() {
                    Ok(target) => {
                        state.lock().unwrap().set_reboot(target, crate::daemon_state::RebootState::Requested);
                        send_command_frame(radio.as_mut(), &state, target, own_addr, Setting::Reboot);
                        pending_commands.push(PendingCommand { target, setting: Setting::Reboot, sent_at: Instant::now(), attempts: 1 });
                    }
                    Err(_) => log::error!("REBOOT needs a node address: {:?}", rest),
                }
            } else if let Some(rest) = cmd.strip_prefix("SETTIME ") {
                // `SETTIME <addr|all>` — the node sets its SI master's clock.
                let who = rest.trim();
                let targets: Option<Vec<u16>> = if who == "all" {
                    let mut all: Vec<u16> = state.lock().unwrap().nodes.keys().copied().collect();
                    all.sort_unstable();
                    Some(all)
                } else {
                    who.parse::<u16>().ok().map(|a| vec![a])
                };
                match targets {
                    Some(targets) => {
                        for target in targets {
                            state.lock().unwrap().set_si_clock(target, crate::daemon_state::SiClockState::Requested);
                            settime_queue.push_back(target);
                        }
                    }
                    None => log::error!("SETTIME expects <addr|all>: {:?}", rest),
                }
            } else if let Some(rest) = cmd.strip_prefix("UPDATE ") {
                // `UPDATE <addr|all> [force]` — see Setting::Update.
                let mut words = rest.split_whitespace();
                let who = words.next().unwrap_or("");
                let force = match words.next() {
                    None => Some(false),
                    Some("force") => Some(true),
                    Some(_) => None,
                };
                let targets: Option<Vec<u16>> = if who == "all" {
                    let mut all: Vec<u16> = state.lock().unwrap().nodes.keys().copied().collect();
                    all.sort_unstable();
                    Some(all)
                } else {
                    who.parse::<u16>().ok().map(|a| vec![a])
                };
                match (targets, force, words.next()) {
                    (Some(targets), Some(force), None) => {
                        for target in targets {
                            state.lock().unwrap().set_update(target, crate::daemon_state::UpdateState::Requested);
                            update_queue.push_back((target, force));
                        }
                    }
                    _ => log::error!("UPDATE expects <addr|all> [force]: {:?}", rest),
                }
            } else if let Some(rest) = cmd.strip_prefix("SETPOWER ") {
                // This base station's transmit power, changed while running.
                match crate::settings::parse_base_power(rest) {
                    Ok(dbm) => match radio.set_tx_power(dbm as i8) {
                        Ok(()) => {
                            log::info!("transmit power set to {dbm} dBm");
                            log_event(&state, format!("TXPOWER {dbm}"));
                        }
                        Err(e) => {
                            log::error!("setting transmit power failed: {e}");
                            log_event(&state, format!("ERR transmit power: {e}"));
                        }
                    },
                    Err(e) => log::error!("SETPOWER: {e}"),
                }
            } else if let Some(rest) = cmd.strip_prefix("QUERYVERSION ") {
                if let Ok(target) = rest.trim().parse::<u16>() {
                    // Fire-and-forget, unlike CMD's retry-tracked
                    // pending_commands — this is a one-off diagnostic
                    // action, not safety/data-critical config, so an
                    // operator just re-issuing it if nothing comes back is
                    // an acceptable substitute for automatic retry.
                    let frame = Frame::VersionQuery { target };
                    let payload = frame.encode();
                    match radio.send(target, payload.as_bytes()) {
                        Ok(()) => {
                            log::info!("VQUERY to {}", target);
                            log_event(&state, format!("TX {} {}", target, payload));
                        }
                        Err(e) => {
                            log::error!("VQUERY send failed: {}", e);
                            log_event(&state, format!("ERR VQUERY: {}", e));
                        }
                    }
                }
            } else if let Some(rest) = cmd.strip_prefix("TESTPUNCH ") {
                // Stored like a real punch, with source "test" so it stays
                // identifiable as synthetic.
                let mut parts = rest.splitn(3, ' ');
                match (parts.next(), parts.next(), parts.next()) {
                    (Some(card_str), Some(station_str), Some(time_str)) => {
                        match (card_str.parse::<u32>(), station_str.parse::<u8>(), time_str.parse::<u32>()) {
                            (Ok(card_id), Ok(station), Ok(time_s)) => {
                                let cid = competition_id.lock().unwrap().clone();
                                match store.record(card_id, station, time_s, "test", &cid) {
                                    Ok(_) => {
                                        log::info!("test punch recorded: card {} station {} time {}", card_id, station, time_s);
                                        log_event(&state, format!("TESTPUNCHOK {} {} {}", card_id, station, time_s));
                                    }
                                    Err(e) => {
                                        log::error!("failed to record test punch: {}", e);
                                        log_event(&state, format!("ERR TESTPUNCH: {}", e));
                                    }
                                }
                            }
                            _ => log_event(&state, "ERR TESTPUNCH: bad numeric fields".to_string()),
                        }
                    }
                    _ => log_event(&state, "ERR TESTPUNCH: usage TESTPUNCH <card_id> <station> <time_s>".to_string()),
                }
            }
        }

        state.lock().unwrap().expire_pings(std::time::SystemTime::now());
        pending_commands.retain_mut(|cmd| {
            if cmd.sent_at.elapsed() < CMD_RETRY_INTERVAL {
                return true;
            }
            if cmd.attempts >= CMD_MAX_ATTEMPTS {
                log::warn!("CMD to {} ({:?}) gave up after {} attempts", cmd.target, cmd.setting, cmd.attempts);
                log_event(&state, format!("CMDERR {} {}", cmd.target, cmd.setting.encode()));
                if matches!(cmd.setting, Setting::TestPunch { .. }) {
                    state.lock().unwrap().test_punch_event(cmd.target, crate::daemon_state::TestPunchEvent::Failed);
                }
                if cmd.setting == Setting::Reboot {
                    state.lock().unwrap().set_reboot(cmd.target, crate::daemon_state::RebootState::NoAnswer);
                }
                if matches!(cmd.setting, Setting::Update { .. }) {
                    state.lock().unwrap().update_no_answer(cmd.target);
                }
                if cmd.setting == Setting::SetSiClock {
                    state.lock().unwrap().si_clock_no_answer(cmd.target);
                }
                return false;
            }
            cmd.attempts += 1;
            cmd.sent_at = Instant::now();
            send_command_frame(radio.as_mut(), &state, cmd.target, own_addr, cmd.setting);
            true
        });
        if let Some((node, acked_at)) = settime_awaiting {
            if acked_at.elapsed() >= SICLOCK_REPORT_TIMEOUT {
                state.lock().unwrap().si_clock_report_missing(node);
                settime_awaiting = None;
            }
        }
        if settime_awaiting.is_none() && !pending_commands.iter().any(|p| p.setting == Setting::SetSiClock) {
            if let Some(target) = settime_queue.pop_front() {
                send_command_frame(radio.as_mut(), &state, target, own_addr, Setting::SetSiClock);
                pending_commands.push(PendingCommand { target, setting: Setting::SetSiClock, sent_at: Instant::now(), attempts: 1 });
            }
        }
        if !pending_commands.iter().any(|p| matches!(p.setting, Setting::Update { .. })) {
            if let Some((target, force)) = update_queue.pop_front() {
                let setting = Setting::Update { force };
                send_command_frame(radio.as_mut(), &state, target, own_addr, setting);
                pending_commands.push(PendingCommand { target, setting, sent_at: Instant::now(), attempts: 1 });
            }
        }

        if let Some(period) = beacon_period {
            if last_beacon.elapsed() >= period {
                last_beacon = Instant::now();
                // Time and UTC offset of this base station, for the nodes'
                // clocks (docs/superpowers/specs/2026-12-08-si-master-clock-sync-design.md).
                let now = chrono::Local::now();
                let beacon = crate::protocol::encode_beacon(
                    now.timestamp().clamp(0, u32::MAX as i64) as u32,
                    (now.offset().local_minus_utc() / 900) as i8,
                );
                match radio.send(0xFFFF, &beacon) {
                    Ok(()) => log_event(&state, format!("TX 65535 {}", describe_payload(&beacon))),
                    Err(e) => log_event(&state, format!("ERR beacon: {e}")),
                }
            }
        }


        if last_radio_check.elapsed() >= RADIO_CHECK_INTERVAL {
            last_radio_check = Instant::now();
            match radio.check_and_recover() {
                Ok(None) => {}
                Ok(Some(problem)) => {
                    log::warn!("radio had lost its settings ({}), re-initialized it", problem);
                    log_event(&state, format!("WARN radio re-init: {}", problem));
                }
                Err(e) => {
                    log::error!("radio self-check failed: {}", e);
                    log_event(&state, format!("ERR radio check: {}", e));
                }
            }
        }

        while let Ok(readout) = si_rx.try_recv() {
            // A punch read by this base's own SI reader goes straight into
            // the punch table MeOS reads from.
            let cid = competition_id.lock().unwrap().clone();
            for p in &readout.punches {
                if let Err(e) = store.record(readout.card_id, p.station, p.time_s, "local", &cid) {
                    log::error!("failed to store local punch: {}", e);
                    log_event(&state, format!("ERR store: {}", e));
                }
            }
            log::info!("stored {} punch(es) for card {}", readout.punches.len(), readout.card_id);
        }

        match radio.receive() {
            Ok(Some(pkt)) => {
                let rssi_str = pkt.rssi.map(|r| r.to_string()).unwrap_or_else(|| "-".to_string());
                let rssi_suffix = pkt.rssi.map(|dbm| format!(" (RSSI: {}dBm)", dbm)).unwrap_or_default();

                // Binary hot-path frames (PUNCH/PACK/HB) are checked
                // directly against the raw bytes, before any UTF-8
                // conversion — see sportident.rs's TAG_PUNCH doc comment and
                // docs/protocols/lora_online_control_protocol.md's "Wire
                // Format": these payloads are arbitrary binary, and
                // String::from_utf8_lossy would silently corrupt them
                // (substituting invalid sequences) rather than fail
                // cleanly. Only once none of the three binary shapes match
                // do we fall back to decoding text, for the remaining (rare,
                // genuinely textual) control frames. `payload_display` is
                // always a human-readable description regardless of which
                // branch runs — see describe_payload's doc comment for why
                // this matters even though the wire bytes themselves aren't
                // readable anymore.
                let payload_display;
                if let Some((origin, punch_dest, readout)) = crate::sportident::CardReadout::parse_payload(&pkt.payload) {
                    payload_display = describe_payload(&pkt.payload);
                    log::info!("RX from {}: {}{}", pkt.src_addr, payload_display, rssi_suffix);
                    // LoRa is a broadcast medium — every node in radio range
                    // decodes every packet regardless of what `dest` its
                    // sender used (see CardReadout::to_payload's doc
                    // comment), so this check is the only thing that stops
                    // an uninvolved node from also consuming/acking traffic
                    // meant for someone else. The RX log line above already
                    // gives full visibility into everything overheard.
                    if punch_dest == own_addr {
                        state.lock().unwrap().record_punch(origin, pkt.rssi);
                        log_event(&state, format!("PUNCHRX {} {}", origin, readout.card_id));
                        // Stored where MeOS reads it before the node is acked:
                        // without the ack the node keeps the punch and resends.
                        let cid = competition_id.lock().unwrap().clone();
                        let mut stored = true;
                        for p in &readout.punches {
                            state.lock().unwrap().test_punch_event(
                                origin,
                                crate::daemon_state::TestPunchEvent::PunchReceived { card_id: readout.card_id, station: p.station, time_s: p.time_s },
                            );
                            if let Err(e) = store.record(readout.card_id, p.station, p.time_s, &origin.to_string(), &cid) {
                                log::error!("failed to store punch from {}: {}", origin, e);
                                log_event(&state, format!("ERR store: punch from {} not stored, not acked: {}", origin, e));
                                stored = false;
                                break;
                            }
                        }
                        if stored {
                            let ack = crate::protocol::encode_punch_ack(origin, readout.card_id);
                            match radio.send(pkt.src_addr, &ack) {
                                Ok(()) => log_event(&state, format!("TX {} {}", pkt.src_addr, describe_payload(&ack))),
                                Err(e) => {
                                    log::error!("failed to ack punch: {}", e);
                                    log_event(&state, format!("ERR punch ack to {}: {}", pkt.src_addr, e));
                                }
                            }
                        }
                    }
                } else if let Some((node, card_id)) = crate::protocol::parse_punch_ack(&pkt.payload) {
                    payload_display = describe_payload(&pkt.payload);
                    log::info!("RX from {}: {}{}", pkt.src_addr, payload_display, rssi_suffix);
                    // A base station sends no punches, so a PACK is always
                    // another base's ack to a node: logged only.
                    let _ = (node, card_id);
                } else if crate::protocol::parse_beacon(&pkt.payload).is_some() {
                    // Another base station's beacon: logged, nothing to do.
                    payload_display = describe_payload(&pkt.payload);
                    log_event(&state, format!("RX {} {}", pkt.src_addr, payload_display));
                } else if let Some(hb) = parse_heartbeat(&pkt.payload) {
                    state.lock().unwrap().record_temps(pkt.src_addr, hb.chip_temp_c, hb.battery_temp_c);
                    state.lock().unwrap().record_si_clock_offset(pkt.src_addr, hb.si_clock_offset_s);
                    payload_display = describe_payload(&pkt.payload);
                    log::info!("RX from {}: {}{}", pkt.src_addr, payload_display, rssi_suffix);
                    // Heartbeats don't carry an origin field yet (they can't
                    // relay — see docs/protocols/lora_online_control_protocol.md),
                    // so pkt.src_addr is always the true origin here, unlike
                    // the punch/command branches which use an explicit
                    // `origin`/`commander` field for exactly this reason.
                    state.lock().unwrap().record_heartbeat(pkt.src_addr, hb.battery, hb.si_present, pkt.rssi);
                    let battery_field = hb.battery
                        .map(|(pct, mv)| format!("{} {}", pct, mv))
                        .unwrap_or_else(|| "-".to_string());
                    let si_field = match hb.si_present {
                        Some(true) => "1",
                        Some(false) => "0",
                        None => "-",
                    };
                    log_event(&state, format!("HBRX {} {} {}", pkt.src_addr, battery_field, si_field));
                } else {
                    // None of the binary hot-path shapes matched — only now
                    // is it safe to assume text, for the remaining plain-text
                    // control frames (CMD/ACK/VQUERY/VERSION/CACK). A lossy
                    // decode here is fine: this daemon never sends any of
                    // those frames as anything but valid UTF-8, so lossiness
                    // only ever shows up on genuinely foreign/corrupt input,
                    // which Frame::parse then correctly rejects anyway.
                    let payload = String::from_utf8_lossy(&pkt.payload).into_owned();
                    payload_display = payload.clone();
                    log::info!("RX from {}: {}{}", pkt.src_addr, payload, rssi_suffix);
                    if let Some(frame) = Frame::parse(&payload) {
                    match frame {
                        // Only nodes answer config/status queries.
                        Frame::ConfigQuery { .. } | Frame::StatusQuery { .. } => {}
                        // Result of "set SI clock"; also proves the command
                        // arrived, so its retries stop.
                        Frame::SiClockReport { origin, result } => {
                            pending_commands.retain(|p| !(p.target == origin && p.setting == Setting::SetSiClock));
                            if settime_awaiting.is_some_and(|(n, _)| n == origin) {
                                settime_awaiting = None;
                            }
                            state.lock().unwrap().record_si_clock_report(origin, &result);
                            log_event(&state, format!("SICLOCKRX {}", payload.strip_prefix("SICLOCK ").unwrap_or(&payload)));
                        }
                        // Firmware update progress. Recorded from whoever
                        // overheard it and not relayed — same accepted
                        // limitation as VERSION/HB.
                        Frame::Ota { origin, progress } => {
                            // A report proves the command arrived: stop retrying.
                            pending_commands.retain(|p| !(p.target == origin && matches!(p.setting, Setting::Update { .. })));
                            state.lock().unwrap().record_ota(origin, &progress);
                            log_event(&state, format!("OTARX {}", payload.strip_prefix("OTA ").unwrap_or(&payload)));
                        }
                        Frame::ConfigReport { origin, fields } => {
                            state.lock().unwrap().record_config(origin, fields);
                        }
                        Frame::StatusReport { origin, battery, si_present, queue, uptime_s } => {
                            state.lock().unwrap().record_status(origin, battery, si_present, queue, uptime_s);
                        }
                        ref ping @ (Frame::Ping { .. } | Frame::Pong { .. }) => {
                            match crate::protocol::ping_action(ping, own_addr, pkt.src_addr, pkt.rssi) {
                                crate::protocol::PingAction::Forward { to, frame } | crate::protocol::PingAction::Answer { to, frame } => {
                                    send_text_frame(radio.as_mut(), &state, to, &frame.encode());
                                }
                                crate::protocol::PingAction::Done { seq, rssis, .. } => {
                                    state.lock().unwrap().ping_done(seq, rssis);
                                }
                                crate::protocol::PingAction::Ignore => {}
                            }
                        }
                        Frame::Command { target, commander, setting } if target == own_addr => {
                            // Only HeartbeatIntervalSecs is actually
                            // applicable to this daemon itself — the
                            // settings-mode-gated fields (and TxPowerDbm)
                            // exist for esp32-node targets, since
                            // lora-server's own radio parameters are
                            // commissioning-time CLI args, not runtime-
                            // reconfigurable. No ack for anything
                            // unsupported, same as any other out-of-scope
                            // command — the commander's own retry/no-ack
                            // display is the signal that this daemon isn't
                            // the right target for that setting.
                            // No setting applies to the base station itself.
                            log::warn!("ignoring unsupported setting {:?} from {}", setting, pkt.src_addr);
                            let applied = false;
                            if applied {
                                // Ack names the true commander (so a relay
                                // downstream of it knows where to forward this)
                                // but is transmitted to whoever handed us this
                                // packet, same pattern as the binary punch ack.
                                let ack = Frame::Ack { origin: own_addr, commander, setting }.encode();
                                match radio.send(pkt.src_addr, ack.as_bytes()) {
                                    Ok(()) => log_event(&state, format!("TX {} {}", pkt.src_addr, ack)),
                                    Err(e) => {
                                        log::error!("failed to ack command: {}", e);
                                        log_event(&state, format!("ERR command ack to {}: {}", pkt.src_addr, e));
                                    }
                                }
                                log_event(&state, format!("CMDAPPLIED {} {}", commander, setting.encode()));
                            }
                        }
                        Frame::Command { .. } => {
                            // Not addressed to us — ignore.
                        }
                        Frame::Ack { origin, commander, setting } if commander == own_addr => {
                            let had = pending_commands.len();
                            pending_commands.retain(|p| !(p.target == origin && p.setting == setting));
                            if pending_commands.len() < had {
                                log::info!("CMD to {} ({:?}) acked", origin, setting);
                                log_event(&state, format!("CMDOK {} {}", origin, setting.encode()));
                                if matches!(setting, Setting::TestPunch { .. }) {
                                    state.lock().unwrap().test_punch_event(origin, crate::daemon_state::TestPunchEvent::Acked);
                                }
                                if setting == Setting::Reboot {
                                    state.lock().unwrap().set_reboot(origin, crate::daemon_state::RebootState::Acked);
                                }
                                if matches!(setting, Setting::Update { .. }) {
                                    state.lock().unwrap().update_acked(origin);
                                }
                                if setting == Setting::SetSiClock {
                                    state.lock().unwrap().si_clock_acked(origin);
                                    // A retry's repeated ack doesn't restart the wait.
                                    if settime_awaiting.is_none_or(|(n, _)| n != origin) {
                                        settime_awaiting = Some((origin, Instant::now()));
                                    }
                                }
                            }
                        }
                        Frame::Ack { .. } => {
                            // Not relaying and not ours — ignore.
                        }
                        Frame::VersionQuery { target } if target == own_addr => {
                            let report = Frame::VersionReport { origin: own_addr, version: crate::version::VERSION.to_string() };
                            let report_payload = report.encode();
                            match radio.send(pkt.src_addr, report_payload.as_bytes()) {
                                Ok(()) => log_event(&state, format!("TX {} {}", pkt.src_addr, report_payload)),
                                Err(e) => log::error!("failed to reply to version query: {}", e),
                            }
                            log_event(&state, format!("VQUERYRX {}", pkt.src_addr));
                        }
                        Frame::VersionQuery { .. } => {
                            // Not addressed to us — ignore.
                        }
                        Frame::VersionReport { origin, version } => {
                            // No addressing/relay to check — same accepted
                            // limitation as HB (see Frame::VersionReport's
                            // doc comment): recorded from whoever overheard
                            // it, exactly like battery/SI-master state
                            // already is from any overheard HB.
                            state.lock().unwrap().record_version(origin, version.clone());
                            // A node announces its version when it boots — so
                            // after a reboot command this is the proof it
                            // restarted, even if its ack got lost. Stop
                            // retrying, or the retry would reboot it again.
                            let had = pending_commands.len();
                            pending_commands.retain(|p| !(p.target == origin && p.setting == Setting::Reboot));
                            // Same for an update: the boot announcement after
                            // installing proves the command arrived.
                            pending_commands.retain(|p| !(p.target == origin && matches!(p.setting, Setting::Update { .. })));
                            state.lock().unwrap().update_version_seen(origin, &version);
                            if pending_commands.len() < had
                                || state.lock().unwrap().nodes.get(&origin).and_then(|n| n.reboot).is_some_and(|(_, r)| r == crate::daemon_state::RebootState::Acked)
                            {
                                state.lock().unwrap().set_reboot(origin, crate::daemon_state::RebootState::Rebooted);
                            }
                            log_event(&state, format!("VERSIONRX {} {}", origin, version));

                            // Doubles as this base station's answer to "is
                            // node `origin`'s current LoRa mode actually
                            // reaching me?" — see Frame::ConfigAck's doc
                            // comment. Sent unconditionally for every
                            // VersionReport, whether it's a reply to our own
                            // VQUERY or the node's unprompted boot
                            // announcement; harmless either way; simpler
                            // than distinguishing the two.
                            let ack = Frame::ConfigAck { target: origin };
                            let ack_payload = ack.encode();
                            match radio.send(pkt.src_addr, ack_payload.as_bytes()) {
                                Ok(()) => log_event(&state, format!("TX {} {}", pkt.src_addr, ack_payload)),
                                Err(e) => {
                                    log::error!("failed to send config ack: {}", e);
                                    log_event(&state, format!("ERR config ack to {}: {}", pkt.src_addr, e));
                                }
                            }
                        }
                        Frame::ConfigAck { .. } => {
                            // Only ever sent downlink by lora-server itself
                            // (to a node) — nothing here needs to react to
                            // overhearing one.
                        }
                    }
                    }
                }
                log_event(&state, format!("RX {} {} {}", pkt.src_addr, rssi_str, payload_display));
            }
            Ok(None) => {}
            Err(e) => {
                log::error!("RX error: {}", e);
                log_event(&state, format!("ERR RX: {}", e));
            }
        }

        std::thread::sleep(Duration::from_millis(100));
    }
}

// ── Attach mode ───────────────────────────────────────────────────────────────

fn parse_rx_line(line: &str) -> Option<ReceivedPacket> {
    let rest = line.strip_prefix("RX ")?;
    let mut parts = rest.splitn(3, ' ');
    let src: u16 = parts.next()?.parse().ok()?;
    let rssi_str = parts.next()?;
    let rssi: Option<i16> = if rssi_str == "-" { None } else { rssi_str.parse().ok() };
    let text = parts.next().unwrap_or("");
    let mut payload = heapless::Vec::<u8, 240>::new();
    let _ = payload.extend_from_slice(text.as_bytes());
    Some(ReceivedPacket { src_addr: src, payload, rssi })
}

fn parse_status_line(line: &str) -> Option<StatusEvent> {
    if let Some(rest) = line.strip_prefix("HB ") {
        let dest: u16 = rest.trim().parse().ok()?;
        return Some(StatusEvent::Heartbeat { dest });
    }
    if let Some(rest) = line.strip_prefix("TX ") {
        let mut parts = rest.splitn(2, ' ');
        let dest: u16 = parts.next()?.parse().ok()?;
        let payload = parts.next().unwrap_or("").to_string();
        return Some(StatusEvent::Tx { dest, payload });
    }
    if let Some(rest) = line.strip_prefix("ERR ") {
        return Some(StatusEvent::Err(rest.to_string()));
    }
    if let Some(rest) = line.strip_prefix("CMDOK ") {
        let mut parts = rest.splitn(2, ' ');
        let target: u16 = parts.next()?.parse().ok()?;
        let setting = Setting::parse(parts.next()?)?;
        return Some(StatusEvent::CmdOk { target, setting });
    }
    if let Some(rest) = line.strip_prefix("CMDERR ") {
        let mut parts = rest.splitn(2, ' ');
        let target: u16 = parts.next()?.parse().ok()?;
        let setting = Setting::parse(parts.next()?)?;
        return Some(StatusEvent::CmdErr { target, setting });
    }
    if let Some(rest) = line.strip_prefix("HBRX ") {
        // "<node> - <si>" (battery absent) or "<node> <pct> <mv> <si>"
        // (battery present) — token count tells the two apart, since the
        // battery field is a single "-" or a "<pct> <mv>" pair.
        let tokens: Vec<&str> = rest.split(' ').collect();
        let node: u16 = tokens.first()?.parse().ok()?;
        let (battery, si_str) = match tokens.as_slice() {
            [_, "-", si] => (None, *si),
            [_, pct, mv, si] => (Some((pct.parse().ok()?, mv.parse().ok()?)), *si),
            _ => return None,
        };
        let si_present = match si_str {
            "1" => Some(true),
            "0" => Some(false),
            "-" => None,
            _ => return None,
        };
        return Some(StatusEvent::HeartbeatRx { node, battery, si_present });
    }
    if let Some(rest) = line.strip_prefix("TESTPUNCHOK ") {
        let mut parts = rest.splitn(3, ' ');
        let card_id: u32 = parts.next()?.parse().ok()?;
        let station: u8 = parts.next()?.parse().ok()?;
        let time_s: u32 = parts.next()?.parse().ok()?;
        return Some(StatusEvent::TestPunchOk { card_id, station, time_s });
    }
    if let Some(rest) = line.strip_prefix("PACKOK ") {
        let mut parts = rest.splitn(2, ' ');
        let card_id: u32 = parts.next()?.parse().ok()?;
        let acked_by: u16 = parts.next()?.parse().ok()?;
        return Some(StatusEvent::PunchAckOk { card_id, acked_by });
    }
    if let Some(rest) = line.strip_prefix("CMDAPPLIED ") {
        let mut parts = rest.splitn(2, ' ');
        let commander: u16 = parts.next()?.parse().ok()?;
        let setting = Setting::parse(parts.next()?)?;
        return Some(StatusEvent::CmdApplied { commander, setting });
    }
    if let Some(rest) = line.strip_prefix("PUNCHRX ") {
        let mut parts = rest.splitn(2, ' ');
        let origin: u16 = parts.next()?.parse().ok()?;
        let card_id: u32 = parts.next()?.parse().ok()?;
        return Some(StatusEvent::PunchRx { origin, card_id });
    }
    if let Some(rest) = line.strip_prefix("VERSIONRX ") {
        let mut parts = rest.splitn(2, ' ');
        let origin: u16 = parts.next()?.parse().ok()?;
        let version = parts.next()?.to_string();
        return Some(StatusEvent::VersionRx { origin, version });
    }
    None
}

/// How often HttpRadio polls /status.json for new log lines. Short enough
/// that lora-tui feels live; long enough not to hammer a Pi-hosted daemon
/// from a terminal a human is just watching.
const HTTP_POLL_INTERVAL: Duration = Duration::from_millis(500);

#[derive(serde::Deserialize)]
struct HttpLogLine {
    seq: u64,
    line: String,
}

#[derive(serde::Deserialize)]
struct HttpStatusResponse {
    own_addr: u16,
    log: Vec<HttpLogLine>,
}

/// lora-tui's sole transport when attaching to a running daemon — reads GET
/// /status.json (see web.rs), reusing parse_rx_line/parse_status_line since
/// /status.json's log lines are the exact same text log_event() writes to
/// daemon_state. Commands go out as POST /send, /setdest, /cmd, /testpunch,
/// which web.rs forwards to the daemon's own command channel (cmd_tx).
struct HttpRadio {
    base_url: String,
    /// The attached daemon's own LoRa address, discovered from its first
    /// /status.json response rather than trusted from a CLI flag — see
    /// attach()'s doc comment for why lora-tui no longer takes its own
    /// --addr at all.
    own_addr: u16,
    events: std::sync::mpsc::Receiver<ReceivedPacket>,
    status_events: std::sync::mpsc::Receiver<StatusEvent>,
    /// The latest /status.json and when it arrived — see Radio::snapshot.
    snapshot: Arc<Mutex<Option<(serde_json::Value, Instant)>>>,
}

impl HttpRadio {
    fn new(base_url: String) -> Result<Self> {
        let status_url = format!("{}/status.json", base_url);
        let initial_value: serde_json::Value = ureq::get(&status_url)
            .call()
            .map_err(|e| anyhow::anyhow!("cannot reach lora-server at {}: {}", base_url, e))?
            .into_json()
            .map_err(|e| anyhow::anyhow!("bad /status.json from {}: {}", base_url, e))?;
        let initial: HttpStatusResponse = serde_json::from_value(initial_value.clone())
            .map_err(|e| anyhow::anyhow!("bad /status.json from {}: {}", base_url, e))?;

        // Start from seq 0 so the first poll replays the history lora-server
        // still holds: lora-tui shows recent traffic and node health right
        // away instead of an empty screen until the next heartbeat.
        let mut last_seq = 0;
        let own_addr = initial.own_addr;
        let snapshot = Arc::new(Mutex::new(Some((initial_value, Instant::now()))));
        let snapshot_for_thread = Arc::clone(&snapshot);

        let (tx, rx) = std::sync::mpsc::channel();
        let (status_tx, status_rx) = std::sync::mpsc::channel();
        let poll_url = status_url.clone();

        let mut first = true;
        std::thread::spawn(move || loop {
            if !first {
                std::thread::sleep(HTTP_POLL_INTERVAL);
            }
            first = false;

            let resp = match ureq::get(&poll_url).timeout(Duration::from_secs(3)).call() {
                Ok(r) => r,
                Err(e) => {
                    log::warn!("status poll of {} failed: {}", poll_url, e);
                    continue;
                }
            };
            let value: serde_json::Value = match resp.into_json() {
                Ok(v) => v,
                Err(e) => {
                    log::warn!("bad /status.json from {}: {}", poll_url, e);
                    continue;
                }
            };
            let parsed: HttpStatusResponse = match serde_json::from_value(value.clone()) {
                Ok(p) => p,
                Err(e) => {
                    log::warn!("bad /status.json from {}: {}", poll_url, e);
                    continue;
                }
            };
            *snapshot_for_thread.lock().unwrap() = Some((value, Instant::now()));

            let mut new_entries: Vec<&HttpLogLine> = parsed.log.iter().filter(|e| e.seq > last_seq).collect();
            if new_entries.is_empty() {
                continue;
            }
            new_entries.sort_by_key(|e| e.seq); // oldest-of-the-new-batch first, preserving event order

            for entry in &new_entries {
                if let Some(pkt) = parse_rx_line(&entry.line) {
                    if tx.send(pkt).is_err() {
                        return;
                    }
                } else if let Some(evt) = parse_status_line(&entry.line) {
                    if status_tx.send(evt).is_err() {
                        return;
                    }
                }
            }
            last_seq = new_entries.last().unwrap().seq;
        });

        Ok(Self { base_url, own_addr, events: rx, status_events: status_rx, snapshot })
    }
}

impl Radio for HttpRadio {
    // Posts to /sendbin (hex-encoded body), not the older /send (raw text
    // body) — a payload here can now be one of the binary hot-path frames
    // (PUNCH/PACK/HB), and lossily reinterpreting arbitrary bytes as UTF-8
    // (the old `String::from_utf8_lossy` approach) would corrupt them.
    // /send's own plain-text contract is untouched — it's still what an
    // operator's manual "send raw payload" action uses — this just gives
    // this daemon-internal caller (e.g. lora-tui forwarding a directly
    // attached SI reader's punches, or its own heartbeat, through a remote
    // daemon) a byte-safe path alongside it. See `to_hex`/`from_hex`.
    fn send(&mut self, _dest: u16, payload: &[u8]) -> Result<()> {
        ureq::post(&format!("{}/sendbin", self.base_url))
            .send_string(&to_hex(payload))
            .map_err(|e| anyhow::anyhow!("POST /sendbin failed: {}", e))?;
        Ok(())
    }

    fn receive(&mut self) -> Result<Option<ReceivedPacket>> {
        Ok(self.events.try_recv().ok())
    }

    fn set_dest(&mut self, dest: u16) -> Result<()> {
        ureq::post(&format!("{}/setdest", self.base_url))
            .send_string(&format!("dest={}", dest))
            .map_err(|e| anyhow::anyhow!("POST /setdest failed: {}", e))?;
        Ok(())
    }

    fn poll_status(&mut self) -> Vec<StatusEvent> {
        self.status_events.try_iter().collect()
    }

    fn snapshot(&self) -> Option<(serde_json::Value, Instant)> {
        self.snapshot.lock().unwrap().clone()
    }

    fn post_form(&self, route: &str, form: &[(&str, &str)]) -> Result<String> {
        match ureq::post(&format!("{}{}", self.base_url, route)).timeout(Duration::from_secs(5)).send_form(form) {
            Ok(r) => Ok(r.into_string().unwrap_or_default()),
            Err(ureq::Error::Status(code, r)) if (300..400).contains(&code) => {
                drop(r);
                Ok(String::new())
            }
            Err(ureq::Error::Status(code, r)) => {
                Err(anyhow::anyhow!("{} ({}): {}", route, code, r.into_string().unwrap_or_default().trim()))
            }
            Err(e) => Err(anyhow::anyhow!("{}: lora-server not answering: {}", route, e)),
        }
    }

    fn send_command(&mut self, _commander: u16, target: u16, heartbeat_interval_secs: u32) -> Result<()> {
        // The daemon fills in its own address as commander when it builds
        // the actual radio frame — an attach client has no radio identity
        // of its own to offer here.
        ureq::post(&format!("{}/cmd", self.base_url))
            .send_string(&format!("target={}&heartbeat_interval_secs={}", target, heartbeat_interval_secs))
            .map_err(|e| anyhow::anyhow!("POST /cmd failed: {}", e))?;
        Ok(())
    }

    fn send_test_punch(&mut self, card_id: u32, station: u8, time_s: u32) -> Result<()> {
        ureq::post(&format!("{}/testpunch", self.base_url))
            .send_string(&format!("card_id={}&station={}&time_s={}", card_id, station, time_s))
            .map_err(|e| anyhow::anyhow!("POST /testpunch failed: {}", e))?;
        Ok(())
    }

    fn query_version(&mut self, target: u16) -> Result<()> {
        ureq::post(&format!("{}/queryversion", self.base_url))
            .send_string(&format!("target={}", target))
            .map_err(|e| anyhow::anyhow!("POST /queryversion failed: {}", e))?;
        Ok(())
    }

    fn set_competition_id(&mut self, id: &str) -> Result<()> {
        ureq::post(&format!("{}/setcompetitionid", self.base_url))
            .send_string(&format!("competition_id={}", id))
            .map_err(|e| anyhow::anyhow!("POST /setcompetitionid failed: {}", e))?;
        Ok(())
    }

    fn send_setting(&mut self, _commander: u16, target: u16, setting: Setting) -> Result<()> {
        // Same reasoning as send_command above — the daemon fills in its
        // own address as commander.
        ureq::post(&format!("{}/setcfg", self.base_url))
            .send_string(&format!("target={}&setting={}", target, setting.encode()))
            .map_err(|e| anyhow::anyhow!("POST /setcfg failed: {}", e))?;
        Ok(())
    }
}

/// `addr` is discovered from the attached daemon itself (its own
/// /status.json response), not taken from the caller — lora-tui no longer
/// has its own --addr flag at all. It used to, but that value was purely
/// cosmetic in attach mode (the daemon always fills in its own real address
/// server-side for anything that actually matters — see send_command's doc
/// comment) and had no way to stay in sync with whatever daemon you
/// actually pointed lora-tui at, so a stale/mismatched default was the only
/// possible outcome for anyone not manually overriding it every time.
pub fn attach(server_url: &str, dest: u16) -> Result<()> {
    let server_url = server_url.trim_end_matches('/').to_string();
    let radio = HttpRadio::new(server_url.clone())?;
    let addr = radio.own_addr;
    let (_, si_rx) = std::sync::mpsc::channel();
    crate::ui::run_app(format!("attached via {}", server_url), addr, dest, Box::new(radio), 0, si_rx)
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_mhz_to_hz_handles_decimal_mhz() {
        assert_eq!(super::mhz_to_hz(433.92).unwrap(), 433_920_000);
        assert_eq!(super::mhz_to_hz(433.0).unwrap(), 433_000_000);
        assert_eq!(super::mhz_to_hz(869.525).unwrap(), 869_525_000);
        assert!(super::mhz_to_hz(0.0).is_err());
        assert!(super::mhz_to_hz(f64::NAN).is_err());
        assert!(super::mhz_to_hz(5000.0).is_err());
    }

    use super::*;

    #[test]
    fn test_hex_round_trips_arbitrary_bytes() {
        let bytes: Vec<u8> = (0..=255).collect();
        assert_eq!(from_hex(&to_hex(&bytes)), Some(bytes));
    }

    #[test]
    fn test_hex_encode_matches_known_vector() {
        assert_eq!(to_hex(&[0x00, 0x01, 0xFF]), "0001ff");
        assert_eq!(from_hex("0001ff"), Some(vec![0x00, 0x01, 0xFF]));
    }

    #[test]
    fn test_from_hex_rejects_odd_length_or_non_hex() {
        assert_eq!(from_hex("abc"), None);
        assert_eq!(from_hex("zz"), None);
        assert_eq!(from_hex(""), Some(vec![]));
    }





    #[test]
    fn test_parse_status_line_cmdok() {
        let evt = parse_status_line("CMDOK 5 hb_interval=30").unwrap();
        match evt {
            StatusEvent::CmdOk { target, setting } => {
                assert_eq!(target, 5);
                assert_eq!(setting, Setting::HeartbeatIntervalSecs(30));
            }
            _ => panic!("expected CmdOk"),
        }
    }

    #[test]
    fn test_parse_status_line_cmderr() {
        let evt = parse_status_line("CMDERR 7 hb_interval=45").unwrap();
        match evt {
            StatusEvent::CmdErr { target, setting } => {
                assert_eq!(target, 7);
                assert_eq!(setting, Setting::HeartbeatIntervalSecs(45));
            }
            _ => panic!("expected CmdErr"),
        }
    }

    #[test]
    fn test_parse_status_line_still_handles_existing_events() {
        assert!(matches!(parse_status_line("HB 3").unwrap(), StatusEvent::Heartbeat { dest: 3 }));
        assert!(matches!(parse_status_line("ERR boom").unwrap(), StatusEvent::Err(m) if m == "boom"));
        assert!(parse_status_line("garbage").is_none());
    }

    #[test]
    fn test_parse_status_line_hbrx_with_battery_and_si() {
        let evt = parse_status_line("HBRX 5 82 3950 1").unwrap();
        assert_eq!(evt, StatusEvent::HeartbeatRx { node: 5, battery: Some((82, 3950)), si_present: Some(true) });
    }

    #[test]
    fn test_parse_status_line_hbrx_no_battery_si_absent() {
        let evt = parse_status_line("HBRX 5 - 0").unwrap();
        assert_eq!(evt, StatusEvent::HeartbeatRx { node: 5, battery: None, si_present: Some(false) });
    }

    #[test]
    fn test_parse_status_line_hbrx_no_si_reported() {
        // Old-style relay/no-SI-concept heartbeat forward: "-" for si means
        // "not reported", distinct from an explicit "0" (SI master absent).
        let evt = parse_status_line("HBRX 5 - -").unwrap();
        assert_eq!(evt, StatusEvent::HeartbeatRx { node: 5, battery: None, si_present: None });
    }

    #[test]
    fn test_parse_status_line_packok() {
        let evt = parse_status_line("PACKOK 123456 5").unwrap();
        assert_eq!(evt, StatusEvent::PunchAckOk { card_id: 123456, acked_by: 5 });
    }

    #[test]
    fn test_parse_status_line_cmdapplied() {
        let evt = parse_status_line("CMDAPPLIED 1 hb_interval=30").unwrap();
        assert_eq!(evt, StatusEvent::CmdApplied { commander: 1, setting: Setting::HeartbeatIntervalSecs(30) });
    }

    #[test]
    fn test_parse_status_line_punchrx() {
        let evt = parse_status_line("PUNCHRX 10 123456").unwrap();
        assert_eq!(evt, StatusEvent::PunchRx { origin: 10, card_id: 123456 });
    }

    #[test]
    fn test_parse_status_line_versionrx() {
        let evt = parse_status_line("VERSIONRX 10 0.1.0+a1b2c3d4.dirty").unwrap();
        assert_eq!(evt, StatusEvent::VersionRx { origin: 10, version: "0.1.0+a1b2c3d4.dirty".to_string() });
    }

    fn free_test_listen_addr() -> String {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        format!("127.0.0.1:{port}")
    }

    fn wait_for_server(base_url: &str) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if ureq::get(&format!("{base_url}/status.json")).call().is_ok() {
                return;
            }
            if Instant::now() >= deadline {
                panic!("server at {base_url} never came up");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Real end-to-end check of HttpRadio's command path against a real
    /// web::spawn_server instance: send_command should reach the daemon's
    /// command channel as exactly "CMD <target> <secs>" — what
    /// run_daemon_loop's cmd_rx dispatch expects.
    #[test]
    fn test_http_radio_send_command_reaches_daemon_command_channel() {
        let state = crate::daemon_state::new_shared();
        let radio_ready = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<String>();
        let listen = free_test_listen_addr();
        crate::web::spawn_server(listen.clone(), crate::web::test_context(5, state, radio_ready, cmd_tx));
        let base_url = format!("http://{listen}");
        wait_for_server(&base_url);

        let mut radio = HttpRadio::new(base_url).unwrap();
        // Discovered from /status.json's own_addr (this server was spawned
        // with own_addr=5 above), not from any caller-supplied value — this
        // is what attach() uses in place of a --addr flag now.
        assert_eq!(radio.own_addr, 5);
        radio.send_command(1, 5, 30).unwrap();

        let cmd = cmd_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(cmd, "CMD 5 30");
    }

    #[test]
    fn http_radio_snapshot_has_nodes() {
        let state = crate::daemon_state::new_shared();
        state.lock().unwrap().record_heartbeat(10, Some((80, 3900)), Some(true), Some(-70));
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<String>();
        let listen = free_test_listen_addr();
        crate::web::spawn_server(listen.clone(), crate::web::test_context(5, Arc::clone(&state), Arc::new(std::sync::atomic::AtomicBool::new(true)), cmd_tx));
        let base_url = format!("http://{listen}");
        wait_for_server(&base_url);

        let radio = HttpRadio::new(base_url).unwrap();
        let (snap, _at) = radio.snapshot().expect("a snapshot right after attach");
        assert_eq!(snap["nodes"][0]["addr"], 10);
        assert_eq!(snap["nodes"][0]["last_rssi"], -70);
    }

    #[test]
    fn http_radio_replays_existing_log_on_attach() {
        let state = crate::daemon_state::new_shared();
        state.lock().unwrap().push_log("HBRX 5 77 3900 1".to_string());
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<String>();
        let listen = free_test_listen_addr();
        crate::web::spawn_server(listen.clone(), crate::web::test_context(5, Arc::clone(&state), Arc::new(std::sync::atomic::AtomicBool::new(true)), cmd_tx));
        let base_url = format!("http://{listen}");
        wait_for_server(&base_url);

        let mut radio = HttpRadio::new(base_url).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if radio.poll_status().iter().any(|e| matches!(e, StatusEvent::HeartbeatRx { node: 5, .. })) {
                break;
            }
            assert!(Instant::now() < deadline, "the heartbeat logged before attach was never replayed");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn http_radio_post_form_returns_server_error_text() {
        let state = crate::daemon_state::new_shared();
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<String>();
        let listen = free_test_listen_addr();
        crate::web::spawn_server(listen.clone(), crate::web::test_context(5, state, Arc::new(std::sync::atomic::AtomicBool::new(true)), cmd_tx));
        let base_url = format!("http://{listen}");
        wait_for_server(&base_url);

        let radio = HttpRadio::new(base_url).unwrap();
        let err = radio.post_form("/settestcard", &[("test_card_id", "x")]).unwrap_err().to_string();
        assert!(err.contains("not a card number"), "{err}");
        assert!(radio.post_form("/settestcard", &[("test_card_id", "511764")]).is_ok());
    }

    /// Confirms the other half of HttpRadio: log lines pushed into
    /// daemon_state (as run_daemon_loop's log_event would) actually surface
    /// as a ReceivedPacket via receive() and a StatusEvent via poll_status()
    /// after the background poller picks them up from /status.json — not
    /// just that HttpRadio compiles against the trait.
    #[test]
    fn test_http_radio_polls_new_log_lines_into_events_and_status() {
        let state = crate::daemon_state::new_shared();
        let radio_ready = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<String>();
        let listen = free_test_listen_addr();
        crate::web::spawn_server(listen.clone(), crate::web::test_context(5, Arc::clone(&state), radio_ready, cmd_tx));
        let base_url = format!("http://{listen}");
        wait_for_server(&base_url);

        let mut radio = HttpRadio::new(base_url).unwrap();

        state.lock().unwrap().push_log("RX 5 -80 PUNCH 5 123456 31:100".to_string());
        state.lock().unwrap().push_log("HBRX 5 77 3900 1".to_string());

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut got_pkt = false;
        let mut got_evt = false;
        while Instant::now() < deadline && !(got_pkt && got_evt) {
            if let Ok(Some(pkt)) = radio.receive() {
                assert_eq!(pkt.src_addr, 5);
                got_pkt = true;
            }
            for evt in radio.poll_status() {
                if let StatusEvent::HeartbeatRx { node, battery, si_present } = evt {
                    assert_eq!(node, 5);
                    assert_eq!(battery, Some((77, 3900)));
                    assert_eq!(si_present, Some(true));
                    got_evt = true;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(got_pkt, "never received the RX-derived packet via HTTP polling");
        assert!(got_evt, "never received the HBRX-derived status event via HTTP polling");
    }

    #[test]
    fn heartbeat_with_temperatures_round_trips() {
        let encoded = encode_node_heartbeat(Some((82, 3950)), Some(true), Some(41), Some(-5));
        // 5 base bytes, then [type 1 | len 1][41] and [type 2 | len 1][-5].
        assert_eq!(encoded, vec![TAG_HB, 0x07, 82, 0x0F, 0x6E, 0x11, 41, 0x21, 0xFB]);
        assert_eq!(
            parse_heartbeat(&encoded),
            Some(Heartbeat { battery: Some((82, 3950)), si_present: Some(true), chip_temp_c: Some(41), battery_temp_c: Some(-5), si_clock_offset_s: None })
        );
        let chip_only = encode_node_heartbeat(None, None, Some(41), None);
        assert_eq!(chip_only.len(), 7);
        let hb = parse_heartbeat(&chip_only).unwrap();
        assert_eq!((hb.chip_temp_c, hb.battery_temp_c), (Some(41), None));
    }

    #[test]
    fn heartbeat_fields_are_skipped_by_length() {
        // Old 5-byte heartbeats still parse, without temperatures.
        let old = encode_heartbeat(Some((80, 3900)), Some(true));
        assert_eq!(parse_heartbeat(&old).unwrap().chip_temp_c, None);
        // An unknown field type (7, 3 bytes) is skipped; the next field still reads.
        let hb = parse_heartbeat(&[TAG_HB, 0, 0, 0, 0, 0x73, 1, 2, 3, 0x11, 30]).unwrap();
        assert_eq!(hb.chip_temp_c, Some(30));
        // Extended type (15): the next byte is the type, then the value.
        let hb = parse_heartbeat(&[TAG_HB, 0, 0, 0, 0, 0xF2, 0x99, 9, 9, 0x21, 20]).unwrap();
        assert_eq!(hb.battery_temp_c, Some(20));
        // A known type with an unexpected length is ignored, not misread.
        let hb = parse_heartbeat(&[TAG_HB, 0, 0, 0, 0, 0x12, 41, 0, 0x21, 20]).unwrap();
        assert_eq!((hb.chip_temp_c, hb.battery_temp_c), (None, Some(20)));
        // A field cut short by the end of the packet is dropped; earlier ones kept.
        let hb = parse_heartbeat(&[TAG_HB, 0, 0, 0, 0, 0x11, 30, 0x21]).unwrap();
        assert_eq!((hb.chip_temp_c, hb.battery_temp_c), (Some(30), None));
        // Still rejected: too short for the base fields, or not a heartbeat.
        assert_eq!(parse_heartbeat(&[TAG_HB, 0, 0, 0]), None);
        assert_eq!(parse_heartbeat(&[0x01, 0, 0, 0, 0]), None);
    }

    #[test]
    fn test_heartbeat_round_trips_bare() {
        let encoded = encode_heartbeat(None, None);
        assert_eq!(encoded, vec![TAG_HB, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(parse_heartbeat(&encoded), Some(Heartbeat { battery: None, si_present: None, chip_temp_c: None, battery_temp_c: None, si_clock_offset_s: None }));
    }

    #[test]
    fn test_heartbeat_round_trips_with_battery_and_si_present() {
        let encoded = encode_heartbeat(Some((82, 3950)), Some(true));
        assert_eq!(
            parse_heartbeat(&encoded),
            Some(Heartbeat { battery: Some((82, 3950)), si_present: Some(true), chip_temp_c: None, battery_temp_c: None, si_clock_offset_s: None })
        );
        let encoded = encode_heartbeat(Some((82, 3950)), Some(false));
        assert_eq!(
            parse_heartbeat(&encoded),
            Some(Heartbeat { battery: Some((82, 3950)), si_present: Some(false), chip_temp_c: None, battery_temp_c: None, si_clock_offset_s: None })
        );
    }

    #[test]
    fn test_heartbeat_round_trips_no_battery_but_si_present() {
        let encoded = encode_heartbeat(None, Some(true));
        assert_eq!(parse_heartbeat(&encoded), Some(Heartbeat { battery: None, si_present: Some(true), chip_temp_c: None, battery_temp_c: None, si_clock_offset_s: None }));
    }

    #[test]
    fn test_parse_heartbeat_rejects_wrong_tag_or_length() {
        let mut wrong_tag = encode_heartbeat(Some((82, 3950)), Some(true));
        wrong_tag[0] = 0xFF;
        assert_eq!(parse_heartbeat(&wrong_tag), None);
        assert_eq!(parse_heartbeat(b""), None);
        assert_eq!(parse_heartbeat(&encode_heartbeat(None, None)[..4]), None);
    }

    /// A radio double that just records what was sent and lets a test queue
    /// up canned received packets — no real hardware needed.
    struct FakeRadio {
        sent: Vec<(u16, Vec<u8>)>,
        to_receive: std::collections::VecDeque<ReceivedPacket>,
    }

    impl Radio for FakeRadio {
        fn send(&mut self, dest: u16, payload: &[u8]) -> Result<()> {
            self.sent.push((dest, payload.to_vec()));
            Ok(())
        }
        fn receive(&mut self) -> Result<Option<ReceivedPacket>> {
            Ok(self.to_receive.pop_front())
        }
    }

    // Generic over `impl AsRef<[u8]>` so the same helper builds a
    // ReceivedPacket from either a text frame (`&str`) or one of the binary
    // hot-path frames (`&Vec<u8>`/`&[u8]`) without needing two near-identical
    // functions.
    fn packet(src_addr: u16, payload: impl AsRef<[u8]>) -> ReceivedPacket {
        let mut p = heapless::Vec::<u8, 240>::new();
        let _ = p.extend_from_slice(payload.as_ref());
        ReceivedPacket { src_addr, payload: p, rssi: None }
    }






    #[test]
    fn punch_ack_shows_in_the_traffic_log() {
        let punch = crate::sportident::CardReadout {
            card_id: 511764,
            punches: vec![crate::sportident::ControlPunch { station: 31, time_s: 100 }],
        }.to_payload(10, 2);
        let (_cmd_tx, state, _inbox) = run_loop_with(2, vec![packet(10, &punch)]);
        wait_for_log(&state, |l| l == "TX 10 PACK node=10 card=511764", "punch ack logged as TX");
    }

    #[test]
    fn test_run_daemon_loop_only_consumes_punches_addressed_to_own_addr() {
        let store = Arc::new(crate::meos::store::Store::open(":memory:").unwrap());
        let competition_id: SharedCompetitionId = Arc::new(Mutex::new("comp".to_string()));

        let ours = crate::sportident::CardReadout {
            card_id: 111,
            punches: vec![crate::sportident::ControlPunch { station: 1, time_s: 100 }],
        }.to_payload(10, 2); // origin 10, dest 2 — matches own_addr below
        let not_ours = crate::sportident::CardReadout {
            card_id: 222,
            punches: vec![crate::sportident::ControlPunch { station: 1, time_s: 200 }],
        }.to_payload(10, 99); // dest 99 — a different node entirely

        let radio: Box<dyn Radio> = Box::new(FakeRadio {
            sent: Vec::new(),
            to_receive: std::collections::VecDeque::from(vec![packet(10, &ours), packet(10, &not_ours)]),
        });
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<String>();
        let (_si_tx, si_rx) = std::sync::mpsc::channel();
        let state = crate::daemon_state::new_shared();
        let state_for_check = Arc::clone(&state);

        let pb = Arc::clone(&store);
        std::thread::spawn(move || {
            let _ = run_daemon_loop(
                DaemonIdentity { own_addr: 2, beacon_interval: 0 },
                cmd_rx, radio, si_rx, pb, competition_id, state,
            );
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let stored = store.since(0, "comp").unwrap();
            if stored.iter().any(|p| p.card_id == 111) {
                assert!(stored.iter().all(|p| p.card_id != 222), "punch not addressed to us was consumed anyway");
                break;
            }
            assert!(Instant::now() < deadline, "the punch addressed to us was never buffered");
            std::thread::sleep(Duration::from_millis(10));
        }

        // The consumed punch (only the one addressed to us) should also
        // have bumped node 10's punch_count via the real record_punch call
        // in run_daemon_loop, not just via calling it in isolation.
        assert_eq!(state_for_check.lock().unwrap().nodes[&10].punch_count, 1);

        drop(cmd_tx);
    }

    /// Real run_daemon_loop, not the pure protocol::Frame round-trip already
    /// covered in protocol.rs: confirms a VersionQuery addressed to us
    /// actually gets a VersionReport carrying this daemon's own real
    /// VERSION sent back, over a real (fake) radio.
    #[test]
    fn test_run_daemon_loop_replies_to_version_query_addressed_to_own_addr() {
        let store = Arc::new(crate::meos::store::Store::open(":memory:").unwrap());
        let competition_id: SharedCompetitionId = Arc::new(Mutex::new("comp".to_string()));
        let query = Frame::VersionQuery { target: 2 }.encode();

        let radio: Box<dyn Radio> = Box::new(FakeRadio {
            sent: Vec::new(),
            to_receive: std::collections::VecDeque::from(vec![packet(10, &query)]),
        });
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<String>();
        let (_si_tx, si_rx) = std::sync::mpsc::channel();
        let state = crate::daemon_state::new_shared();
        let state_for_check = Arc::clone(&state);

        std::thread::spawn(move || {
            let _ = run_daemon_loop(
                DaemonIdentity { own_addr: 2, beacon_interval: 0 },
                cmd_rx, radio, si_rx, store, competition_id, state,
            );
        });

        let expected_reply = Frame::VersionReport { origin: 2, version: crate::version::VERSION.to_string() }.encode();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let saw_reply = state_for_check
                .lock()
                .unwrap()
                .log
                .iter()
                .any(|e| e.line == format!("TX 10 {}", expected_reply));
            if saw_reply {
                break;
            }
            assert!(Instant::now() < deadline, "never replied to the version query addressed to us");
            std::thread::sleep(Duration::from_millis(10));
        }

        drop(cmd_tx);
    }

    /// A VersionReport is recorded from whoever sent it, unconditionally —
    /// same accepted no-addressing limitation as HB — so this daemon learns
    /// a node's version passively even when it never asked for it.
    #[test]
    fn test_run_daemon_loop_records_version_report_from_any_node() {
        let store = Arc::new(crate::meos::store::Store::open(":memory:").unwrap());
        let competition_id: SharedCompetitionId = Arc::new(Mutex::new("comp".to_string()));
        let report = Frame::VersionReport { origin: 10, version: "0.1.0+a1b2c3d4".to_string() }.encode();

        let radio: Box<dyn Radio> = Box::new(FakeRadio {
            sent: Vec::new(),
            to_receive: std::collections::VecDeque::from(vec![packet(10, &report)]),
        });
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<String>();
        let (_si_tx, si_rx) = std::sync::mpsc::channel();
        let state = crate::daemon_state::new_shared();
        let state_for_check = Arc::clone(&state);

        std::thread::spawn(move || {
            let _ = run_daemon_loop(
                DaemonIdentity { own_addr: 2, beacon_interval: 0 },
                cmd_rx, radio, si_rx, store, competition_id, state,
            );
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if state_for_check.lock().unwrap().nodes.get(&10).and_then(|n| n.version.clone()).is_some() {
                break;
            }
            assert!(Instant::now() < deadline, "version report from node 10 was never recorded");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(state_for_check.lock().unwrap().nodes[&10].version.as_deref(), Some("0.1.0+a1b2c3d4"));

        drop(cmd_tx);
    }

    /// Receiving a VersionReport — whether it's a reply to our own VQUERY
    /// or a node's unprompted boot announcement — always earns that node a
    /// ConfigAck back, since it's the only signal a freshly booted node has
    /// that its current LoRa mode is actually reaching this base station
    /// (see esp32-node's boot-verification logic and Frame::ConfigAck's
    /// doc comment).
    #[test]
    fn test_run_daemon_loop_sends_config_ack_for_any_version_report() {
        let store = Arc::new(crate::meos::store::Store::open(":memory:").unwrap());
        let competition_id: SharedCompetitionId = Arc::new(Mutex::new("comp".to_string()));
        let report = Frame::VersionReport { origin: 10, version: "0.1.0+a1b2c3d4".to_string() }.encode();

        let radio: Box<dyn Radio> = Box::new(FakeRadio {
            sent: Vec::new(),
            to_receive: std::collections::VecDeque::from(vec![packet(10, &report)]),
        });
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<String>();
        let (_si_tx, si_rx) = std::sync::mpsc::channel();
        let state = crate::daemon_state::new_shared();
        let state_for_check = Arc::clone(&state);

        std::thread::spawn(move || {
            let _ = run_daemon_loop(
                DaemonIdentity { own_addr: 2, beacon_interval: 0 },
                cmd_rx, radio, si_rx, store, competition_id, state,
            );
        });

        let expected_tx = format!("TX 10 {}", Frame::ConfigAck { target: 10 }.encode());
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let sent = state_for_check.lock().unwrap().log.iter().any(|e| e.line == expected_tx);
            if sent {
                break;
            }
            assert!(Instant::now() < deadline, "config ack for node 10 was never sent");
            std::thread::sleep(Duration::from_millis(10));
        }

        drop(cmd_tx);
    }

    /// A QUERYVERSION command (as originated by POST /queryversion — see
    /// web.rs, or lora-tui's /queryversion) sends a real VersionQuery frame
    /// out over the radio toward the daemon's configured `dest`.
    #[test]
    fn test_run_daemon_loop_sends_version_query_on_command() {
        let store = Arc::new(crate::meos::store::Store::open(":memory:").unwrap());
        let competition_id: SharedCompetitionId = Arc::new(Mutex::new("comp".to_string()));
        let radio: Box<dyn Radio> = Box::new(FakeRadio { sent: Vec::new(), to_receive: Default::default() });
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<String>();
        let (_si_tx, si_rx) = std::sync::mpsc::channel();
        let state = crate::daemon_state::new_shared();
        let state_for_check = Arc::clone(&state);

        std::thread::spawn(move || {
            let _ = run_daemon_loop(
                DaemonIdentity { own_addr: 2, beacon_interval: 0 },
                cmd_rx, radio, si_rx, store, competition_id, state,
            );
        });

        cmd_tx.send("QUERYVERSION 10".to_string()).unwrap();

        let expected_tx = format!("TX 10 {}", Frame::VersionQuery { target: 10 }.encode());
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let sent = state_for_check.lock().unwrap().log.iter().any(|e| e.line == expected_tx);
            if sent {
                break;
            }
            assert!(Instant::now() < deadline, "QUERYVERSION command never produced a VQUERY send");
            std::thread::sleep(Duration::from_millis(10));
        }

        drop(cmd_tx);
    }

    /// NODETESTPUNCH turns into a TestPunch Command frame to the node, sent
    /// through the same retry path as SETCFG, and starts tracking it.
    #[test]
    fn test_nodetestpunch_sends_command_frame() {
        let store = Arc::new(crate::meos::store::Store::open(":memory:").unwrap());
        let competition_id: SharedCompetitionId = Arc::new(Mutex::new("comp".to_string()));
        let radio: Box<dyn Radio> = Box::new(FakeRadio { sent: Vec::new(), to_receive: Default::default() });
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<String>();
        let (_si_tx, si_rx) = std::sync::mpsc::channel();
        let state = crate::daemon_state::new_shared();
        let state_for_check = Arc::clone(&state);

        std::thread::spawn(move || {
            let _ = run_daemon_loop(
                DaemonIdentity { own_addr: 2, beacon_interval: 0 },
                cmd_rx, radio, si_rx, store, competition_id, state,
            );
        });

        cmd_tx.send("NODETESTPUNCH 10 31 511764".to_string()).unwrap();

        let prefix = "TX 10 CMD 10 2 testpunch=511764/31/";
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let guard = state_for_check.lock().unwrap();
            if guard.log.iter().any(|e| e.line.starts_with(prefix)) {
                let tp = &guard.node_test_punches[&10];
                assert_eq!((tp.card_id, tp.station), (511764, 31));
                assert_eq!(tp.state, crate::daemon_state::TestPunchState::Commanded);
                break;
            }
            drop(guard);
            assert!(Instant::now() < deadline, "NODETESTPUNCH never produced a TestPunch command send");
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(cmd_tx);
    }

    type Inbox = Arc<Mutex<std::collections::VecDeque<ReceivedPacket>>>;

    /// Like FakeRadio, but the test can keep delivering packets after the
    /// loop has started.
    struct InboxRadio(Inbox);

    impl Radio for InboxRadio {
        fn send(&mut self, _dest: u16, _payload: &[u8]) -> Result<()> {
            Ok(())
        }
        fn receive(&mut self) -> Result<Option<ReceivedPacket>> {
            Ok(self.0.lock().unwrap().pop_front())
        }
        fn set_tx_power(&mut self, _dbm: i8) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn setpower_reconfigures_the_radio() {
        let (cmd_tx, state, _inbox) = run_loop_with(2, vec![]);
        cmd_tx.send("SETPOWER 25".to_string()).unwrap();
        cmd_tx.send("SETPOWER 14".to_string()).unwrap();
        wait_for_log(&state, |l| l == "TXPOWER 14", "power applied");
        assert!(!state.lock().unwrap().log.iter().any(|e| e.line == "TXPOWER 25"), "out of range refused");
    }

    /// Runs a real daemon loop whose radio first receives `incoming`; more
    /// packets can be pushed into the returned inbox later.
    fn run_loop_with(
        own_addr: u16, incoming: Vec<ReceivedPacket>,
    ) -> (std::sync::mpsc::Sender<String>, crate::daemon_state::SharedState, Inbox) {
        run_loop_with_store(own_addr, incoming, Arc::new(crate::meos::store::Store::open(":memory:").unwrap()))
    }

    /// run_loop_with on a given store, competition "comp".
    fn run_loop_with_store(
        own_addr: u16, incoming: Vec<ReceivedPacket>, store: Arc<crate::meos::store::Store>,
    ) -> (std::sync::mpsc::Sender<String>, crate::daemon_state::SharedState, Inbox) {
        let competition_id: SharedCompetitionId = Arc::new(Mutex::new("comp".to_string()));
        let inbox: Inbox = Arc::new(Mutex::new(incoming.into()));
        let radio: Box<dyn Radio> = Box::new(InboxRadio(Arc::clone(&inbox)));
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<String>();
        let (si_tx, si_rx) = std::sync::mpsc::channel();
        let state = crate::daemon_state::new_shared();
        let s = Arc::clone(&state);
        std::thread::spawn(move || {
            let _keep_si_open = si_tx;
            let _ = run_daemon_loop(
                DaemonIdentity { own_addr, beacon_interval: 0 },
                cmd_rx, radio, si_rx, store, competition_id, s,
            );
        });
        (cmd_tx, state, inbox)
    }

    fn wait_for_log(state: &crate::daemon_state::SharedState, pred: impl Fn(&str) -> bool, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if state.lock().unwrap().log.iter().any(|e| pred(&e.line)) {
                return;
            }
            assert!(Instant::now() < deadline, "never saw: {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn punch_from(node: u16, to: u16, card_id: u32, station: u8, time_s: u32) -> ReceivedPacket {
        let readout = crate::sportident::CardReadout { card_id, punches: vec![crate::sportident::ControlPunch { station, time_s }] };
        packet(node, readout.to_payload(node, to))
    }

    #[test]
    fn lora_punch_is_stored_before_ack() {
        let store = Arc::new(crate::meos::store::Store::open(":memory:").unwrap());
        let (_cmd_tx, state, _inbox) = run_loop_with_store(2, vec![punch_from(10, 2, 1234, 31, 36000)], Arc::clone(&store));
        wait_for_log(&state, |l| l == "TX 10 PACK node=10 card=1234", "punch acked");
        let rows = store.since(0, "comp").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].card_id, rows[0].station, rows[0].time_s), (1234, 31, 36000));
        assert_eq!(store.recent("comp", 1).unwrap()[0].source, "10");
    }

    #[test]
    fn local_and_test_punches_are_stored_directly() {
        let store = Arc::new(crate::meos::store::Store::open(":memory:").unwrap());
        let (cmd_tx, state, _inbox) = run_loop_with_store(2, vec![], Arc::clone(&store));
        cmd_tx.send("TESTPUNCH 1234 31 36000".to_string()).unwrap();
        wait_for_log(&state, |l| l == "TESTPUNCHOK 1234 31 36000", "test punch stored");
        assert_eq!(store.recent("comp", 1).unwrap()[0].source, "test");
        std::thread::sleep(Duration::from_millis(300));
        assert!(!state.lock().unwrap().log.iter().any(|e| e.line.starts_with("TX") && e.line.contains("PUNCH")), "nothing transmitted");
    }

    #[test]
    fn punch_not_acked_when_store_fails() {
        let dir = std::env::temp_dir().join(format!("loc-store-fail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("loc.db");
        let _ = std::fs::remove_file(&path);
        let store = Arc::new(crate::meos::store::Store::open(path.to_str().unwrap()).unwrap());
        rusqlite::Connection::open(&path).unwrap().execute_batch("DROP TABLE punches;").unwrap();
        let (cmd_tx, state, _inbox) = run_loop_with_store(2, vec![punch_from(10, 2, 1234, 31, 36000)], store);
        wait_for_log(&state, |l| l.starts_with("ERR store"), "store error logged");
        std::thread::sleep(Duration::from_millis(300));
        assert!(!state.lock().unwrap().log.iter().any(|e| e.line.contains("PACK")), "no ack without a stored punch");
        cmd_tx.send("CFGQUERY 10".to_string()).unwrap();
        wait_for_log(&state, |l| l == "TX 10 CFGQUERY 10", "loop still running");
    }

    #[test]
    fn commands_go_to_the_target() {
        let (cmd_tx, state, _inbox) = run_loop_with(2, vec![]);
        cmd_tx.send("SETTIME 10".to_string()).unwrap();
        wait_for_log(&state, |l| l == "TX 10 CMD 10 2 siclock=1", "command sent to the node itself");
    }

    #[test]
    fn cfgquery_command_sends_frame() {
        let (cmd_tx, state, _inbox) = run_loop_with(2, vec![]);
        cmd_tx.send("CFGQUERY 10".to_string()).unwrap();
        wait_for_log(&state, |l| l == "TX 10 CFGQUERY 10", "CFGQUERY sent to 10");
    }

    #[test]
    fn ping_command_sends_ping_to_first_hop() {
        let (cmd_tx, state, _inbox) = run_loop_with(2, vec![]);
        cmd_tx.send("PING 10,12".to_string()).unwrap();
        wait_for_log(&state, |l| l == "TX 10 PING 1 2,10,12 -", "PING to first hop");
        assert_eq!(state.lock().unwrap().nodes[&12].pings[0].outcome, crate::daemon_state::PingOutcome::Pending);
    }

    #[test]
    fn incoming_ping_for_me_as_relay_is_forwarded() {
        let mut p = packet(1, "PING 4 1,2,12 -");
        p.rssi = Some(-80);
        let (_cmd_tx, state, _inbox) = run_loop_with(2, vec![p]);
        wait_for_log(&state, |l| l == "TX 12 PING 4 1,2,12 -80", "PING forwarded to 12");
    }

    #[test]
    fn incoming_cfg_and_stat_are_recorded() {
        let cfg = "CFG 10 addr=10 dest=1 freq_hz=433920000 sf=11 bw_hz=125000 cr=5 sync_word=18 tx_power_dbm=10 hb_interval=60";
        let (_cmd_tx, state, _inbox) = run_loop_with(1, vec![packet(10, cfg), packet(10, "STAT 10 bat=83/3990 si=1 queue=0 uptime=60")]);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let g = state.lock().unwrap();
            if g.nodes.get(&10).is_some_and(|n| n.config.is_some() && n.status.is_some()) {
                break;
            }
            drop(g);
            assert!(Instant::now() < deadline, "CFG/STAT never recorded");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Like run_loop_with, with a beacon every `beacon_interval` s.
    fn run_loop_with_beacon(own_addr: u16, beacon_interval: u64, incoming: Vec<ReceivedPacket>) -> crate::daemon_state::SharedState {
        let store = Arc::new(crate::meos::store::Store::open(":memory:").unwrap());
        let competition_id: SharedCompetitionId = Arc::new(Mutex::new("comp".to_string()));
        let inbox: Inbox = Arc::new(Mutex::new(incoming.into()));
        let radio: Box<dyn Radio> = Box::new(InboxRadio(Arc::clone(&inbox)));
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<String>();
        let (si_tx, si_rx) = std::sync::mpsc::channel();
        let state = crate::daemon_state::new_shared();
        let s = Arc::clone(&state);
        std::thread::spawn(move || {
            let (_keep_si_open, _keep_cmd_open) = (si_tx, cmd_tx);
            let _ = run_daemon_loop(
                DaemonIdentity { own_addr, beacon_interval },
                cmd_rx, radio, si_rx, store, competition_id, s,
            );
        });
        state
    }

    fn beacons_sent(state: &crate::daemon_state::SharedState) -> usize {
        state.lock().unwrap().log.iter().filter(|e| e.line.starts_with("TX 65535 BEACON ")).count()
    }

    #[test]
    fn beacon_described_with_local_time() {
        let d = describe_payload(&crate::protocol::encode_beacon(1_765_219_445, 4));
        assert_eq!(d, "BEACON 2025-12-08 19:44:05 +01:00");
    }

    #[test]
    fn heartbeat_field3_si_offset() {
        let mut hb = encode_heartbeat(None, Some(true));
        hb.extend_from_slice(&[0x32, 0xFF, 0x38]);
        assert_eq!(parse_heartbeat(&hb).unwrap().si_clock_offset_s, Some(-200));
        assert!(describe_payload(&hb).contains("SI clock -200 s"), "{}", describe_payload(&hb));
    }

    #[test]
    fn beacon_sent_every_interval() {
        let state = run_loop_with_beacon(2, 1, vec![]);
        std::thread::sleep(Duration::from_millis(2500));
        assert!(beacons_sent(&state) >= 2, "expected ≥2 beacons in 2.5 s");
    }

    #[test]
    fn beacon_off_when_zero() {
        let state = run_loop_with_beacon(2, 0, vec![]);
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(beacons_sent(&state), 0);
    }

    #[test]
    fn beacon_from_other_base_is_ignored() {
        let state = run_loop_with_beacon(2, 0, vec![packet(5, crate::protocol::encode_beacon(1_765_219_445, 4))]);
        wait_for_log(&state, |l| l.starts_with("RX 5 BEACON "), "beacon received");
        assert!(state.lock().unwrap().nodes.is_empty(), "another base is not a node");
    }

    fn wait_update(state: &crate::daemon_state::SharedState, node: u16, want: crate::daemon_state::UpdateState, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if state.lock().unwrap().nodes.get(&node).and_then(|n| n.update.as_ref()).is_some_and(|u| u.state == want) {
                return;
            }
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn update_command_sends_cmd_and_tracks_ack() {
        use crate::daemon_state::UpdateState;
        let (cmd_tx, state, inbox) = run_loop_with(2, vec![]);
        cmd_tx.send("UPDATE 10".to_string()).unwrap();
        wait_for_log(&state, |l| l == "TX 10 CMD 10 2 update=1", "update command sent");
        wait_update(&state, 10, UpdateState::Requested, "update never marked requested");
        inbox.lock().unwrap().push_back(packet(10, "ACK 10 2 update=1"));
        wait_update(&state, 10, UpdateState::Acked, "update never marked acked");
        std::thread::sleep(CMD_RETRY_INTERVAL + Duration::from_millis(300));
        let sends = state.lock().unwrap().log.iter().filter(|e| e.line == "TX 10 CMD 10 2 update=1").count();
        assert_eq!(sends, 1, "an acked update must not be re-sent");
    }

    #[test]
    fn settime_command_sends_and_tracks() {
        use crate::daemon_state::SiClockState;
        let (cmd_tx, state, inbox) = run_loop_with(2, vec![]);
        cmd_tx.send("SETTIME 10".to_string()).unwrap();
        wait_for_log(&state, |l| l == "TX 10 CMD 10 2 siclock=1", "siclock command sent");
        inbox.lock().unwrap().push_back(packet(10, "ACK 10 2 siclock=1"));
        inbox.lock().unwrap().push_back(packet(10, "SICLOCK 10 ok 0"));
        let deadline = Instant::now() + Duration::from_secs(3);
        while state.lock().unwrap().nodes.get(&10).and_then(|n| n.si_clock_set.as_ref()).map(|c| c.state) != Some(SiClockState::Ok) {
            assert!(Instant::now() < deadline, "SICLOCK never recorded");
            std::thread::sleep(Duration::from_millis(10));
        }
        wait_for_log(&state, |l| l == "SICLOCKRX 10 ok 0", "report logged");
    }

    #[test]
    fn settime_all_one_at_a_time() {
        let (cmd_tx, state, inbox) = run_loop_with(2, vec![]);
        state.lock().unwrap().record_heartbeat(10, None, None, None);
        state.lock().unwrap().record_heartbeat(11, None, None, None);
        cmd_tx.send("SETTIME all".to_string()).unwrap();
        wait_for_log(&state, |l| l == "TX 10 CMD 10 2 siclock=1", "sent to 10");
        std::thread::sleep(Duration::from_millis(400));
        assert!(!state.lock().unwrap().log.iter().any(|e| e.line == "TX 11 CMD 11 2 siclock=1"), "11 waits for 10");
        inbox.lock().unwrap().push_back(packet(10, "ACK 10 2 siclock=1"));
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            !state.lock().unwrap().log.iter().any(|e| e.line == "TX 11 CMD 11 2 siclock=1"),
            "11 waits for 10's SICLOCK report, which follows the ack at once"
        );
        inbox.lock().unwrap().push_back(packet(10, "SICLOCK 10 ok 0"));
        wait_for_log(&state, |l| l == "TX 11 CMD 11 2 siclock=1", "sent to 11 after 10 reported");
    }

    #[test]
    fn settime_acked_without_report_becomes_no_answer() {
        use crate::daemon_state::SiClockState;
        let (cmd_tx, state, inbox) = run_loop_with(2, vec![]);
        state.lock().unwrap().record_heartbeat(10, None, None, None);
        state.lock().unwrap().record_heartbeat(11, None, None, None);
        cmd_tx.send("SETTIME all".to_string()).unwrap();
        wait_for_log(&state, |l| l == "TX 10 CMD 10 2 siclock=1", "sent to 10");
        inbox.lock().unwrap().push_back(packet(10, "ACK 10 2 siclock=1"));
        wait_for_log(&state, |l| l == "TX 11 CMD 11 2 siclock=1", "11 goes once 10's report is overdue");
        let s = state.lock().unwrap().nodes[&10].si_clock_set.as_ref().unwrap().state;
        assert_eq!(s, SiClockState::NoAnswer);
    }

    #[test]
    fn heartbeat_si_offset_is_recorded() {
        let mut hb = encode_heartbeat(None, Some(true));
        hb.extend_from_slice(&[0x32, 0x2D, 0x00]); // +11520 s
        let (_cmd_tx, state, _inbox) = run_loop_with(2, vec![packet(10, &hb)]);
        let deadline = Instant::now() + Duration::from_secs(3);
        while state.lock().unwrap().nodes.get(&10).and_then(|n| n.si_clock_offset_s) != Some(11520) {
            assert!(Instant::now() < deadline, "offset never recorded");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn update_force_wire() {
        let (cmd_tx, state, _inbox) = run_loop_with(2, vec![]);
        cmd_tx.send("UPDATE 10 force".to_string()).unwrap();
        wait_for_log(&state, |l| l == "TX 10 CMD 10 2 update=force", "forced update command sent");
    }

    #[test]
    fn update_all_sends_one_node_at_a_time() {
        use crate::daemon_state::UpdateState;
        let (cmd_tx, state, inbox) = run_loop_with(2, vec![]);
        state.lock().unwrap().record_heartbeat(10, None, None, None);
        state.lock().unwrap().record_heartbeat(11, None, None, None);
        cmd_tx.send("UPDATE all".to_string()).unwrap();
        wait_for_log(&state, |l| l == "TX 10 CMD 10 2 update=1", "update sent to 10");
        wait_update(&state, 11, UpdateState::Requested, "11 never marked requested");
        std::thread::sleep(Duration::from_millis(500));
        let sent_11 = state.lock().unwrap().log.iter().any(|e| e.line == "TX 11 CMD 11 2 update=1");
        assert!(!sent_11, "node 11 must wait until node 10 answered");
        inbox.lock().unwrap().push_back(packet(10, "ACK 10 2 update=1"));
        wait_for_log(&state, |l| l == "TX 11 CMD 11 2 update=1", "update sent to 11 after 10 acked");
    }

    #[test]
    fn ota_frame_clears_pending_update_retry() {
        let (cmd_tx, state, inbox) = run_loop_with(2, vec![]);
        cmd_tx.send("UPDATE 10".to_string()).unwrap();
        wait_for_log(&state, |l| l == "TX 10 CMD 10 2 update=1", "update command sent");
        inbox.lock().unwrap().push_back(packet(10, "OTA 10 checking"));
        wait_for_log(&state, |l| l == "OTARX 10 checking", "OTA frame received");
        std::thread::sleep(CMD_RETRY_INTERVAL + Duration::from_millis(300));
        let sends = state.lock().unwrap().log.iter().filter(|e| e.line == "TX 10 CMD 10 2 update=1").count();
        assert_eq!(sends, 1, "an OTA report proves the command arrived — no retry");
    }

    #[test]
    fn ota_frames_and_version_complete_update() {
        use crate::daemon_state::UpdateState;
        let (cmd_tx, state, inbox) = run_loop_with(2, vec![]);
        cmd_tx.send("UPDATE 10".to_string()).unwrap();
        wait_for_log(&state, |l| l == "TX 10 CMD 10 2 update=1", "update command sent");
        for p in ["ACK 10 2 update=1", "OTA 10 checking", "OTA 10 downloading 0.4.1+x", "VERSION 10 0.4.1+x"] {
            inbox.lock().unwrap().push_back(packet(10, p));
        }
        wait_update(&state, 10, UpdateState::Updated, "update never marked updated");
        wait_for_log(&state, |l| l == "OTARX 10 downloading 0.4.1+x", "OTA frame logged");
    }

    #[test]
    fn version_clears_pending_update_retry() {
        let (cmd_tx, state, inbox) = run_loop_with(2, vec![]);
        cmd_tx.send("UPDATE 10".to_string()).unwrap();
        wait_for_log(&state, |l| l == "TX 10 CMD 10 2 update=1", "update command sent");
        inbox.lock().unwrap().push_back(packet(10, "VERSION 10 0.4.1+x"));
        wait_for_log(&state, |l| l == "VERSIONRX 10 0.4.1+x", "version received");
        std::thread::sleep(CMD_RETRY_INTERVAL + Duration::from_millis(300));
        let sends = state.lock().unwrap().log.iter().filter(|e| e.line == "TX 10 CMD 10 2 update=1").count();
        assert_eq!(sends, 1, "the update must not be re-sent once the node announced itself");
    }

    #[test]
    fn version_report_completes_pending_reboot() {
        let (cmd_tx, state, inbox) = run_loop_with(2, vec![]);
        cmd_tx.send("REBOOT 10".to_string()).unwrap();
        wait_for_log(&state, |l| l == "TX 10 CMD 10 2 reboot=1", "reboot command sent");
        // The node restarts before its ack gets through, then announces itself.
        inbox.lock().unwrap().push_back(packet(10, "VERSION 10 0.2.0+x"));
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let g = state.lock().unwrap();
            if g.nodes.get(&10).and_then(|n| n.reboot.as_ref()).is_some_and(|r| r.1 == crate::daemon_state::RebootState::Rebooted) {
                break;
            }
            drop(g);
            assert!(Instant::now() < deadline, "reboot never marked rebooted");
            std::thread::sleep(Duration::from_millis(10));
        }
        // No further reboot commands after the retry interval.
        std::thread::sleep(CMD_RETRY_INTERVAL + Duration::from_millis(300));
        let resends = state.lock().unwrap().log.iter().filter(|e| e.line == "TX 10 CMD 10 2 reboot=1").count();
        assert_eq!(resends, 1, "the reboot must not be re-sent once the node announced itself");
    }

    /// SETCFG is the generic counterpart to CMD (see protocol.rs's module
    /// doc comment) — proves it reaches a real run_daemon_loop and produces
    /// a Command frame carrying whatever Setting it was given, not just
    /// HeartbeatIntervalSecs.
    #[test]
    fn test_run_daemon_loop_sends_command_frame_on_setcfg() {
        let store = Arc::new(crate::meos::store::Store::open(":memory:").unwrap());
        let competition_id: SharedCompetitionId = Arc::new(Mutex::new("comp".to_string()));
        let radio: Box<dyn Radio> = Box::new(FakeRadio { sent: Vec::new(), to_receive: Default::default() });
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<String>();
        let (_si_tx, si_rx) = std::sync::mpsc::channel();
        let state = crate::daemon_state::new_shared();
        let state_for_check = Arc::clone(&state);

        std::thread::spawn(move || {
            let _ = run_daemon_loop(
                DaemonIdentity { own_addr: 2, beacon_interval: 0 },
                cmd_rx, radio, si_rx, store, competition_id, state,
            );
        });

        cmd_tx.send("SETCFG 10 sf=11".to_string()).unwrap();

        let expected_frame = Frame::Command { target: 10, commander: 2, setting: Setting::Sf(11) };
        let expected_tx = format!("TX 10 {}", expected_frame.encode());
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let sent = state_for_check.lock().unwrap().log.iter().any(|e| e.line == expected_tx);
            if sent {
                break;
            }
            assert!(Instant::now() < deadline, "SETCFG command never produced a Command send");
            std::thread::sleep(Duration::from_millis(10));
        }

        drop(cmd_tx);
    }
}
