//! ESP32-S3 SportIdent punch relay node.
//!
//! Normal operation starts immediately from whatever's in NVS (or the
//! defaults on first boot) — no boot-time Wi-Fi window by default. Instead,
//! the radio's current LoRa mode (freq/sf/bw_hz/cr/sync_word) has 30 seconds
//! after boot to earn a `ConfigAck` from the base station (see
//! `CONFIG_VERIFY_WINDOW` below and docs/protocols/lora_online_control_protocol.md,
//! "RF Parameters"); if none arrives, it's reverted to a known-good standard
//! mode *for the rest of this boot only* — NVS is untouched, so a power
//! cycle tries the original saved value again from scratch, rather than the
//! node quietly getting stuck on "standard" forever after one bad reading
//! (e.g. a stretch of interference right at boot). The old Wi-Fi config
//! portal (wifi_config.rs) that used to be the only way to change these
//! still exists, just disabled by default — see Cargo.toml's
//! `wifi-config-portal` feature — superseded by a LoRa-triggered settings
//! mode (`Setting::SettingsMode` in protocol.rs, and this file's Command
//! dispatch in the main loop below): the base station puts a node into
//! settings mode, stages any number of field changes, then exits — which
//! saves and reboots, running the same post-boot verification window a bad
//! value would otherwise need to survive. Reads punches from the SI master
//! over USB (cp210x.rs + sportident.rs) and relays them to the base station
//! over LoRa, using the same wire format lora-server already parses. The
//! pending-punch queue is allocated in PSRAM (psram.rs), not the main heap.
//!
//! Build with `--features debug-console` for a bench/debug variant that
//! skips SI-master reading entirely so the USB serial console stays live
//! for the whole session (normally lost partway through boot once
//! cp210x::install() switches the native USB port into host mode), and
//! relays the persisted checkpoint log over LoRa right after the radio
//! comes up, before anything that could hang — see Cargo.toml's
//! debug-console feature. Never flash that build to a real field node.
//!
//! TX/CAD completion is detected via plain SPI IRQ_FLAGS polling
//! (`Sx127xSpi::new()`), not DIO0 — matching lora-server's own default
//! (it only wires DIO0 when given `--dio0-pin`, which the deployed base
//! station doesn't pass). Both DIO0 strategies tried here (GPIO-level
//! polling and a real interrupt) showed radio.send() reporting success in
//! ~10ms at SF11 (real CAD+TX takes 280ms+) without anything actually
//! reaching the base station, on 2026-09-12 field tests; SPI-only polling
//! is slower per completion check but doesn't depend on DIO0 wiring at
//! all. See git history (esp32_node_field_hardware memory / this repo's
//! commit log around that date) before reintroducing DIO0 here.

// `Allocator` is nightly-only; the esp-rs Xtensa toolchain is itself a
// nightly build, so this is available — see psram.rs's own doc comment for
// what breaks if this ever moves to a stable compiler.
#![feature(allocator_api)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use esp_idf_hal::peripherals::Peripherals;
#[cfg(feature = "wifi-config-portal")]
use esp_idf_svc::eventloop::EspSystemEventLoop;

use sx127x::{Bandwidth, CodingRate, Config as RadioConfig, LoraRadio};

// The prototype's ADC battery sense; pcb-v1 uses the power module's fuel gauge.
#[cfg(feature = "board-proto")]
mod battery;
mod board;
mod node_status;
mod chip_temp;
mod clock;
mod config;
// Unreachable under the debug-console feature (main() skips
// cp210x::install() entirely there) — see Cargo.toml's debug-console
// feature and main()'s own comment at that call site.
#[cfg_attr(feature = "debug-console", allow(dead_code))]
mod cp210x;
mod ota;
mod ota_meta;
mod persistent_log;
mod protocol;
mod psram;
mod si_clock;
mod gateway;
mod net;
mod nvs_queue;
mod queue_blob;
mod settings;
mod settings_store;
mod sportident;
// Disabled by default — see its own doc comment and Cargo.toml's
// wifi-config-portal feature.
#[cfg(feature = "wifi-config-portal")]
mod wifi_config;

use config::NodeConfig;
use psram::PsramAllocator;
use sportident::CardReadout;

/// How often an unacked punch is retried — matches lora-server's own
/// PUNCH_RETRY_INTERVAL exactly (not load-bearing for correctness, just
/// consistent with the rest of the fleet). No give-up count: a punch is
/// real event data, retried indefinitely rather than dropped, per
/// docs/protocols/lora_online_control_protocol.md's "Punch Delivery".
const PUNCH_RETRY_INTERVAL: Duration = Duration::from_secs(5);

/// Matches lora-server's own --heartbeat-interval default. Sent from the
/// main thread, entirely independent of whether an SI master is connected
/// (see spawn_si_reader_thread) — a node with a dead/unplugged reader but a
/// healthy radio should still show up as alive to the base station, not go
/// silent just because wait_for_si_master is blocked. Live-changeable via a
/// `Setting::HeartbeatIntervalSecs` command (main()'s Command dispatch) —
/// not persisted, so a reboot resets it back to this default, same as
/// lora-server's own `heartbeat_period` (backend.rs).
const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);

/// How long a freshly booted node gives its current LoRa mode to earn a
/// `ConfigAck` from the base station before giving up and reverting to
/// `NodeConfig::standard_rf()` for the rest of this boot (see main()). 30s,
/// not some fraction of a second — LoRa drops packets routinely, and both
/// the outbound boot announcement and the inbound ack can each be lost
/// independently, so this needs enough margin for a few retries, not just
/// one round trip.
const CONFIG_VERIFY_WINDOW: Duration = Duration::from_secs(30);

/// How often the boot announcement is re-sent while still waiting on a
/// `ConfigAck` — several attempts across `CONFIG_VERIFY_WINDOW` rather than
/// one, so a single lost packet (in either direction) can't by itself cause
/// a false "this config doesn't work" conclusion and an unnecessary revert.
const CONFIG_VERIFY_RETRY_INTERVAL: Duration = Duration::from_secs(10);

/// How long a normal (non-debug-console) build keeps the native USB port in
/// device/console mode after boot before `cp210x::install()` switches it to
/// host mode for SI-master reading — see that call's own doc comment for why
/// the switch costs the serial console for the rest of the boot. Gives
/// anyone watching a live console (no SI reader plugged in, no need for the
/// debug-console build) a window to see boot/radio/config-verify output
/// before it goes dark, without needing a special build for it.
const USB_HOST_DELAY: Duration = Duration::from_secs(10);

struct PendingPunch {
    card_id: u32,
    payload: Vec<u8>,
    sent_at: Instant,
    attempts: u32,
}

/// Owns the SI master connection end-to-end: (re)connecting, reading
/// punches, and noticing disconnects — entirely on its own thread, so a
/// missing/dead SI master never blocks the radio/heartbeat loop in main()
/// (see DEFAULT_HEARTBEAT_INTERVAL's doc comment). Hands punches to the main thread
/// over `punch_tx` rather than touching the radio directly, mirroring
/// lora-server's own split between sportident.rs's hotplug thread and
/// run_daemon_loop's radio ownership. `si_present` is flipped false the
/// instant a connection is lost or not yet established, true only once the
/// SI master actually answers — main() reports this as-is in every
/// heartbeat rather than only while actively reading punches.
///
/// Unreachable under the debug-console feature (main() never calls this
/// there) — see Cargo.toml's debug-console feature.
#[cfg_attr(feature = "debug-console", allow(dead_code))]
fn spawn_si_reader_thread(punch_tx: mpsc::Sender<CardReadout>, si_present: Arc<AtomicBool>, si_clock_link: SiClockLink) {
    let SiClockLink { settime_rx, result_tx, offset_s } = si_clock_link;
    let store_offset = {
        let offset_s = Arc::clone(&offset_s);
        move |o: Option<i32>| offset_s.store(o.unwrap_or(SI_OFFSET_UNKNOWN), Ordering::SeqCst)
    };
    std::thread::Builder::new()
        .name("si-reader".into())
        .spawn(move || loop {
            log::info!("waiting for SI master (VID {:#06x} PID {:#06x})...", sportident::SI_VID, sportident::SI_PID);
            si_present.store(false, Ordering::SeqCst);
            store_offset(None);
            let transport = cp210x::wait_for_si_master(sportident::SI_PID, sportident::SI_BAUD);
            // Asked while no master was connected.
            while settime_rx.try_recv().is_ok() {
                let _ = result_tx.send(protocol::SiClockResult::NoMaster);
            }
            si_present.store(true, Ordering::SeqCst);
            log::info!("SI master connected");
            let mut si_reader = sportident::SiReader::new(transport);
            // Read the master's clock as soon as the node's clock is synced
            // (usually a beacon after the master connected), then retried
            // while unknown — see si_clock::should_measure.
            let mut last_measure: Option<Instant> = None;

            loop {
                let known = offset_s.load(Ordering::SeqCst) != SI_OFFSET_UNKNOWN;
                if si_clock::should_measure(known, clock::synced(), last_measure.map(|t| t.elapsed().as_secs())) {
                    last_measure = Some(Instant::now());
                    store_offset(measure_si_offset(&mut si_reader));
                }
                if si_reader.transport().is_disconnected() {
                    log::warn!("SI master disconnected — will reconnect");
                    si_present.store(false, Ordering::SeqCst);
                    break;
                }
                if settime_rx.try_recv().is_ok() {
                    let (result, measured) = set_si_master_clock(&mut si_reader);
                    log::info!("SI master clock set: {:?}", result);
                    store_offset(measured);
                    let _ = result_tx.send(result);
                }
                match si_reader.read_event() {
                    Ok(Some(sportident::SiEvent::CardReadout(readout))) => {
                        log::info!("read SI card {} ({} punches)", readout.card_id, readout.punches.len());
                        // An autosend punch is stamped by the master's clock just now.
                        if let (Some(t12), Some(node)) = (si_reader.take_autosend_time_12h(), clock::local_seconds_of_day()) {
                            store_offset(Some(si_clock::offset_12h_s(t12, node)));
                        }
                        if punch_tx.send(readout).is_err() {
                            // Main thread is gone (panicked/exited) — nothing
                            // left to hand punches to.
                            return;
                        }
                    }
                    Ok(Some(sportident::SiEvent::CardRemoved)) => {}
                    Ok(None) => {}
                    Err(e) => log::warn!("SI read error: {:?}", e),
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        })
        .expect("failed to spawn SI reader thread");
}

/// What the SI thread shares with main() about the master's clock.
struct SiClockLink {
    /// "Set the master's clock now" (a `siclock=1` command).
    settime_rx: mpsc::Receiver<()>,
    /// What came of it, for main() to report to the base.
    result_tx: mpsc::Sender<protocol::SiClockResult>,
    /// The master's clock offset (s) or SI_OFFSET_UNKNOWN.
    offset_s: Arc<AtomicI32>,
}

const SI_OFFSET_UNKNOWN: i32 = i32::MIN;

/// After a SET TIME the master must read back within this (s) of the node.
const SI_SET_TOLERANCE_S: i32 = 2;

/// How far the master's clock is off the (synced) node clock, read with GET
/// TIME. None while the node isn't synced or the master doesn't answer.
#[cfg_attr(feature = "debug-console", allow(dead_code))]
fn measure_si_offset<T: std::io::Read + std::io::Write>(si: &mut sportident::SiReader<T>) -> Option<i32> {
    if !clock::synced() {
        return None;
    }
    let t = si.get_time().map_err(|e| log::warn!("SI master clock not read: {:?}", e)).ok()?;
    let node = clock::local_seconds_of_day()?;
    let offset = si_clock::offset_s(si_clock::si_seconds_of_day(&t), node);
    if si_clock::out_of_sync(offset) {
        log::warn!("SI master clock is off by {} s", offset);
    }
    Some(offset)
}

/// Sets the master's clock from the node's synced clock and checks it.
/// Only ever called for a `siclock=1` command.
#[cfg_attr(feature = "debug-console", allow(dead_code))]
fn set_si_master_clock<T: std::io::Read + std::io::Write>(
    si: &mut sportident::SiReader<T>,
) -> (protocol::SiClockResult, Option<i32>) {
    use protocol::SiClockResult;
    let Some(now_ms) = clock::now_unix_ms() else { return (SiClockResult::NotSynced, None) };
    if let Err(e) = si.set_time(&si_clock::si_time_bytes(now_ms, clock::utc_offset_s())) {
        log::warn!("SI master clock not set: {:?}", e);
        return (SiClockResult::Failed, measure_si_offset(si));
    }
    let measured = measure_si_offset(si);
    let result = match measured {
        Some(o) if o.abs() <= SI_SET_TOLERANCE_S => SiClockResult::Ok(o),
        _ => SiClockResult::Failed,
    };
    (result, measured)
}

/// `<semver>+<git-sha>[.dirty]`, e.g. "0.1.0+a1b2c3d4" or
/// "0.1.0+a1b2c3d4.dirty" — same scheme as lora-server's and roc-server's
/// own version.rs (no shared crate to hang one definition off of). SEMVER
/// comes from the repo-root VERSION file, GIT_SHA from `git describe`; both
/// embedded by build.rs. Logged on every boot below — the only way to tell
/// what firmware an unattended field node is actually running without
/// physically re-flashing it to find out.
const VERSION: &str = concat!(env!("SEMVER"), "+", env!("GIT_SHA"));

// TX power stays outside NodeConfig: it's commandable live over LoRa via
// `Setting::TxPowerDbm` (see "Command Packets" in
// docs/protocols/lora_online_control_protocol.md and main()'s Command
// dispatch) — applied immediately, no settings mode — unlike SF/BW/CR/freq/
// sync_word/addr/dest, which can strand a node if misapplied (see Setting's
// doc comment in protocol.rs). It IS persisted, under its own NVS key (see
// config::load_tx_power), so a power raised in the field survives a
// reboot. This default applies until a command first sets one.
const DEFAULT_TX_POWER_DBM: i8 = 10;

/// How often the main loop reads back the radio's settings — see the
/// self-check right above the heartbeat send.
const RADIO_CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// First-boot defaults. addr=10 is this node's own address; dest=1 targets
/// lora-base-station directly (its LoRa address, not an IP — see
/// docs/protocols/lora_online_control_protocol.md). The LoRa mode fields
/// (freq/sync_word/sf/bw_hz/cr) are `NodeConfig::standard_rf()`'s values —
/// see its doc comment for why a brand new node and a node recovering from
/// a bad mode both land on exactly the same numbers.
fn default_config() -> NodeConfig {
    NodeConfig {
        addr: 10,
        dest: 1,
        freq_hz: config::STANDARD_FREQ_HZ,
        sync_word: config::STANDARD_SYNC_WORD,
        sf: config::STANDARD_SF,
        bw_hz: config::STANDARD_BW_HZ,
        cr: config::STANDARD_CR,
    }
}

/// Recovers from a send failure by forcing a real hardware reset and full
/// register re-init (`configure()` calls `hardware_reset()` first thing) —
/// cheap insurance against a specific, observed failure mode: a timed-out
/// send can leave the chip in a state that plain per-attempt register
/// rewrites (which every send already does) don't clear, so every following
/// attempt — even `channel_activity_detected()`'s own CAD check, before any
/// transmission is even attempted — keeps failing too, forever, until the
/// node is physically power-cycled. Nothing else here ever re-initializes
/// the chip once boot's own `radio.configure()` call succeeds, so without
/// this a single bad transmission was permanent for the rest of that boot.
/// Best-effort: if the reconfigure itself fails, just log it and let the
/// next scheduled send attempt (which will likely also fail) try again —
/// there's nothing more targeted to fall back to here.
fn recover_radio<R: LoraRadio>(radio: &mut R, radio_config: &RadioConfig)
where
    R::Error: std::fmt::Debug,
{
    log::warn!("attempting radio recovery: forcing hardware reset + reconfigure");
    if let Err(e) = radio.configure(radio_config) {
        log::error!("radio recovery reconfigure failed: {:?}", e);
    }
}

/// Applies one field to the staged config if (and only if) this node is
/// currently in settings mode — returns whether it did, which the caller
/// uses to decide whether to Ack (see main()'s Command dispatch). A
/// rejection here is a normal, expected outcome, not an error: it's the
/// signal a commander sees as "no ack" when it sends a settings-mode-gated
/// field to a node that was never actually put into settings mode first.
fn stage_setting(settings_mode: &mut Option<NodeConfig>, src_addr: u16, apply: impl FnOnce(&mut NodeConfig)) -> bool {
    match settings_mode {
        Some(pending) => {
            apply(pending);
            true
        }
        None => {
            log::warn!("rejecting settings-mode-gated setting from {:#06x} — node not in settings mode", src_addr);
            false
        }
    }
}

fn main() -> anyhow::Result<()> {
    // Required on every esp-idf-svc std binary before touching any ESP-IDF
    // API — links libc/newlib patches the IDF needs.
    esp_idf_svc::sys::link_patches();
    esp_idf_svc::log::EspLogger::initialize_default();

    // First line out on every boot, deliberately before anything else can
    // fail — an unattended field node rebooting on its own (brownout,
    // watchdog, panic) is otherwise invisible; this is the only way to tell
    // "power-cycled on purpose" apart from "crashed" after the fact from a
    // serial log.
    let reset_reason = esp_idf_hal::reset::ResetReason::get();
    log::info!("esp32-node {} booting (reset reason: {:?})", VERSION, reset_reason);
    // Captured this early so the USB_HOST_DELAY wait below (right before
    // cp210x::install() steals the console) accounts for time already
    // spent on radio/config setup, instead of adding a flat 10s on top of
    // whatever that took.
    let boot_instant = Instant::now();

    let peripherals = Peripherals::take()?;

    let nvs = Arc::new(Mutex::new(config::open_nvs()?));
    // Mutable: the ack-based verification below can revert this to
    // `standard_rf()` mid-boot if the value loaded here goes unacknowledged
    // (see CONFIG_VERIFY_WINDOW).
    // Everything the device is set up with (settings_store.rs); the LoRa
    // part goes on as `current`, which settings mode can change live.
    let settings = settings_store::load(&nvs.lock().unwrap(), default_config(), DEFAULT_TX_POWER_DBM);
    log::info!("role {:?}, number {}, sends to {}", settings.role, settings.addr, settings.dest);
    let mut current = NodeConfig::from_settings(&settings);

    // First persistent-log checkpoint of this boot — see persistent_log.rs's
    // doc comment for why this exists at all: a crash later in this same
    // boot (brownout, panic, watchdog) means the live serial console is
    // long gone by the time it happens (cp210x::install(), below, steals
    // it), but this survives in NVS for the *next* boot's Wi-Fi portal
    // (/log, when the wifi-config-portal feature is enabled) to show —
    // telling you how far this boot actually got.
    persistent_log::append(&mut nvs.lock().unwrap(), &format!("boot: {:?}", reset_reason));

    #[cfg(feature = "wifi-config-portal")]
    {
        let sysloop = EspSystemEventLoop::take()?;
        // Either returns after the window closes with `current` still
        // accurate (nothing saved), or a save inside the portal calls
        // esp_restart() directly and this call never returns at all.
        // NodeConfig is Copy, so passing it here doesn't consume the
        // binding `current` is still needed below.
        wifi_config::run(peripherals.modem, sysloop, Arc::clone(&nvs), current)?;
    }

    // Firmware updates over Wi-Fi (ota.rs). Not available in a
    // wifi-config-portal build, which has already used the modem above.
    // A gateway keeps Wi-Fi up itself (gateway.rs), so it gets the modem.
    #[cfg(not(feature = "wifi-config-portal"))]
    let (updater, mut gateway_modem) = if settings.role == settings::Role::Gateway {
        (None, Some(peripherals.modem))
    } else {
        (Some(ota::Updater::new(peripherals.modem, esp_idf_svc::eventloop::EspSystemEventLoop::take()?, VERSION)), None)
    };
    #[cfg(feature = "wifi-config-portal")]
    let updater: Option<ota::Updater> = None;
    let (ota_tx, ota_rx) = mpsc::channel::<ota::OtaEvent>();

    // Everything that differs between node boards (radio, battery, USB
    // power for the SI master, display) comes from the board module.
    let board::Hardware { mut radio, mut battery, mut usb, mut display } =
        board::take(peripherals.spi2, peripherals.adc1, peripherals.i2c0, peripherals.pins)?;
    log::info!("board {}", board::NAME);

    // Live-changeable via Setting::TxPowerDbm (see main loop's Command
    // dispatch), saved to NVS on change, restored here on boot.
    let mut tx_power_dbm: i8 = settings.radio.tx_power_dbm;
    log::info!("TX power {}dBm", tx_power_dbm);

    // current.bw_hz/cr fall back to the same 125kHz/4:5 defaults on an
    // unrecognized value (e.g. a NodeConfig saved by older firmware) — see
    // NodeConfig::bw_hz's doc comment for why this is a soft fallback here,
    // unlike lora-server's --bw-hz/--cr which just refuse to start.
    //
    // Mutable: rebuilt from `current` if the config-verification logic below
    // reverts to `standard_rf()`, so every `recover_radio(&mut radio,
    // &radio_config)` call site elsewhere in this function keeps using
    // whichever config is actually live, not the one boot started with.
    let mut radio_config = RadioConfig {
        freq_hz: current.freq_hz,
        addr: current.addr,
        spreading_factor: current.sf,
        bandwidth: Bandwidth::from_hz(current.bw_hz).unwrap_or(Bandwidth::Khz125),
        coding_rate: CodingRate::from_denominator(current.cr).unwrap_or(CodingRate::Cr4_5),
        sync_word: current.sync_word,
        tx_power_dbm,
        ..Default::default()
    };
    radio
        .configure(&radio_config)
        .map_err(|e| anyhow::anyhow!("radio configure failed: {:?}", e))?;

    // Diagnostic sanity check, not used by any radio logic: RegVersion is a
    // fixed silicon ID, 0x12 on every real SX1276/77/78/79. Anything else
    // (0x00, 0xFF, or garbage) means SPI isn't actually reaching a live
    // chip at all — wrong wiring, a dead/unpowered module, or a stuck
    // MISO/MOSI line — which would make every other radio.* result
    // meaningless regardless of DIO0 strategy or timeout tuning.
    board::radio_identify(&mut radio);

    // The gateway role takes over from here (gateway.rs): no SI reader, no
    // node loop.
    #[cfg(not(feature = "wifi-config-portal"))]
    if let Some(modem) = gateway_modem.take() {
        gateway::run(
            settings.clone(),
            gateway::Hardware {
                radio,
                radio_config,
                battery,
                display,
                modem,
                sysloop: esp_idf_svc::eventloop::EspSystemEventLoop::take()?,
                nvs: Arc::clone(&nvs),
                boot: boot_instant,
            },
            VERSION,
        );
    }

    log::info!(
        "esp32-node up: addr={} dest={} freq={}Hz sf={} bw={}Hz cr=4/{} sync_word={:#04x}",
        current.addr, current.dest, current.freq_hz, current.sf, current.bw_hz, current.cr, current.sync_word
    );
    persistent_log::append(&mut nvs.lock().unwrap(), "radio up");

    // Relays the persisted checkpoint log (persistent_log.rs — normally
    // only visible via the Wi-Fi portal's /log page, itself disabled by
    // default) over LoRa instead, as plain uplink text frames, right here —
    // as early as possible after the radio comes up, before anything else
    // this boot does that could hang or fail. The point: if a bug further
    // down (heartbeat send, config verification, ...) leaves this boot
    // stuck with no way to get a live serial console attached (e.g.
    // powering from a bench supply on a different machine than the one
    // watching logs), the checkpoint history — including how far the
    // *previous*, now-stuck boot got — has already gone out over the air
    // and shows up in lora-tui/the web dashboard regardless. Each line is
    // its own frame (not one combined payload) since the persisted history
    // can exceed a single LoRa packet's payload limit, and losing one frame
    // to a collision shouldn't take the rest with it. Gated behind
    // debug-console since normal field operation has no use for this
    // (extra boot-time airtime, and a technician isn't watching lora-tui
    // during ordinary deployment) — this is purely a bring-up/bench
    // debugging aid.
    #[cfg(feature = "debug-console")]
    {
        let lines = persistent_log::read_lines(&nvs.lock().unwrap());
        log::info!("debug-console: relaying {} persistent-log line(s) over LoRa", lines.len());
        for (i, line) in lines.iter().enumerate() {
            let payload = format!("DBGLOG {}/{} {}", i + 1, lines.len(), line);
            match radio.send(current.dest, payload.as_bytes()) {
                Ok(()) => log::info!("DBGLOG to {:#06x}: {}", current.dest, payload),
                Err(e) => {
                    log::warn!("debug-console: failed to relay log line: {:?}", e);
                    recover_radio(&mut radio, &radio_config);
                }
            }
            // Purely to keep the dashboard/lora-tui log readable one line at
            // a time rather than as a burst — radio.send() already blocks
            // until each frame's airtime is actually done, so this isn't
            // needed for correctness, just legibility.
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    // Announced once immediately, then re-announced every
    // CONFIG_VERIFY_RETRY_INTERVAL until either a ConfigAck arrives or
    // CONFIG_VERIFY_WINDOW elapses (see the main loop below) — this is now
    // also the node's "is my current LoRa mode actually reaching the base
    // station" probe, not just a passive version-reporting convenience, so
    // it can no longer stay a true one-shot fire-and-forget send the way it
    // was before that mattered.
    let boot_report = protocol::encode_version_report(current.addr, VERSION);
    match radio.send(current.dest, boot_report.as_bytes()) {
        Ok(()) => {
            log::info!("VERSION to {:#06x}: {}", current.dest, boot_report);
            persistent_log::append(&mut nvs.lock().unwrap(), "boot announce: ok");
        }
        Err(e) => {
            log::warn!("boot version announcement failed: {:?}", e);
            persistent_log::append(&mut nvs.lock().unwrap(), &format!("boot announce: err {:?}", e));
            recover_radio(&mut radio, &radio_config);
        }
    }

    // Config-verification state (see CONFIG_VERIFY_WINDOW's doc comment).
    // `config_pending` covers both "still waiting" and "already reverted" —
    // once false, the main loop below never touches this again for the rest
    // of the boot, whether that's because a ConfigAck actually arrived or
    // because giving up already happened.
    let config_verify_deadline = Instant::now() + CONFIG_VERIFY_WINDOW;
    let mut config_pending = true;
    let mut last_config_verify_announce = Instant::now();

    // The ESP32-S3's own temperature sensor (the chip, not the air). A
    // failure only means heartbeats go out without a chip temperature.
    let chip_temp = chip_temp::ChipTemp::new()
        .inspect_err(|e| log::warn!("chip temperature sensor unavailable: {:?}", e))
        .ok();
    // Live-changeable via Setting::HeartbeatIntervalSecs (see main loop's
    // Command dispatch) — not persisted, resets to
    // DEFAULT_HEARTBEAT_INTERVAL on reboot.
    let mut heartbeat_interval = DEFAULT_HEARTBEAT_INTERVAL;
    let mut last_heartbeat = Instant::now() - heartbeat_interval; // send one immediately on boot
    let mut last_radio_check = Instant::now();
    // Settings mode (see main loop's Command dispatch and Setting's doc
    // comment in protocol.rs): `None` = normal operation; `Some(pending)` =
    // staging a config change, `pending` being a working copy of `current`
    // that settings-mode-gated Command frames mutate in place. Nothing here
    // touches the live radio until `Setting::SettingsMode(false)` saves
    // `pending` and reboots — so an in-progress settings-mode session can
    // never itself break the ongoing command exchange with the base
    // station, even if the fields being staged (sync word, SF, ...) would
    // otherwise be exactly the ones that could.
    let mut settings_mode: Option<config::NodeConfig> = None;
    // Included in each persisted heartbeat checkpoint below — lets the next
    // boot's /log page distinguish "died on the very first attempt" from
    // "ran fine for a while, then died", not just "died somewhere".
    let mut hb_attempt: u32 = 0;

    // SI master connection lives entirely on its own thread now (see
    // spawn_si_reader_thread's doc comment) — this thread never blocks on
    // it, so radio RX/ack handling and heartbeats keep running even with no
    // reader plugged in at all.
    let (punch_tx, punch_rx) = mpsc::channel::<CardReadout>();
    let si_present = Arc::new(AtomicBool::new(false));
    // SI master clock: settime requests to the SI thread, its results back,
    // and the master's measured offset (see spawn_si_reader_thread).
    let (settime_tx, settime_rx) = mpsc::channel::<()>();
    let (si_clock_tx, si_clock_rx) = mpsc::channel::<protocol::SiClockResult>();
    let si_offset = Arc::new(AtomicI32::new(SI_OFFSET_UNKNOWN));

    #[cfg(not(feature = "debug-console"))]
    {
        // cp210x::install() switches the native USB port into host mode —
        // see cp210x.rs and this project's chat history for why that steals
        // the serial console for the rest of the boot. The debug-console
        // feature (Cargo.toml) skips this (and SI reading) entirely so the
        // console survives instead, for exactly the debugging situation
        // this comment is attached to. USB_HOST_DELAY buys the same console
        // visibility for a normal build too, for its first few seconds:
        // subtracting what boot/radio/config setup already took means this
        // never waits longer than USB_HOST_DELAY total since power-on.
        if !usb.host_power_on() {
            // pcb-v1 with a PC on USB-C: stay a USB device (console and
            // flashing keep working), never power VBUS, no SI master.
            log::warn!("PC on USB: staying in device mode, no SI master");
            persistent_log::append(&mut nvs.lock().unwrap(), "usb: PC connected, device mode");
        } else {
        let elapsed = boot_instant.elapsed();
        if elapsed < USB_HOST_DELAY {
            std::thread::sleep(USB_HOST_DELAY - elapsed);
        }
        // Last line the serial monitor shows on a normal build: the port
        // drops off the host PC as soon as install() takes it over, so
        // log the switch *before* making it. The persisted entries are for
        // the debug /log page, since nothing after this reaches the console.
        log::info!(
            "USB: switching from device (serial console) to host mode for SI master, {}ms after boot; console disconnects now",
            boot_instant.elapsed().as_millis()
        );
        if let Err(e) = cp210x::install() {
            persistent_log::append(&mut nvs.lock().unwrap(), &format!("usb host mode: err {:?}", e));
            return Err(e);
        }
        log::info!("USB: host mode active, waiting for SI master");
        persistent_log::append(&mut nvs.lock().unwrap(), "usb host mode: ok");
        spawn_si_reader_thread(
            punch_tx,
            Arc::clone(&si_present),
            SiClockLink { settime_rx, result_tx: si_clock_tx.clone(), offset_s: Arc::clone(&si_offset) },
        );
        }
    }
    #[cfg(feature = "debug-console")]
    {
        // No producer for punch_tx in this build — drop it explicitly
        // rather than leave it an unused binding; punch_rx.try_recv() in
        // the main loop below simply never yields anything, and
        // si_present stays false forever, same as a node with no reader
        // plugged in at all.
        drop(punch_tx);
        drop(settime_rx);
        log::warn!("debug-console build: SI master reading is disabled so the USB console stays available — never flash this to a field node");
    }

    // Punches read from the SI master land here first — actual transmission
    // (and its stop-and-wait retry) is driven by this queue below, mirroring
    // lora-server's own punch_buffer/PendingPunch design, minus persistence
    // across a reboot (see docs/protocols/lora_online_control_protocol.md's
    // "Punch Delivery"). Losing this queue on a crash/power cycle — unlike
    // the RPi's SQLite-backed buffer — is a known gap, not something worth
    // solving before this link is proven on real hardware.
    //
    // Allocated in PSRAM (see psram.rs), not the main heap — this queue is
    // the one place a backlog could actually grow (a burst of punches
    // arriving faster than the stop-and-wait ack lets them drain), so it's
    // the one worth pinning off the scarce internal RAM.
    let mut punch_queue: VecDeque<CardReadout, PsramAllocator> = VecDeque::new_in(PsramAllocator);
    let mut pending_punch: Option<PendingPunch> = None;
    // Last test punch queued by command — see protocol::is_repeat_test_punch.
    let mut last_test_punch: Option<(u32, u8, u32)> = None;

    // The radio is up and the main loop starts: if this boot is the first
    // after an OTA update, keep the new firmware (cancels the rollback).
    ota::mark_running_valid();
    // When the base station was last heard and how strong (BEACON or any
    // frame from `current.dest`) — shown on the board's display.
    let mut base_link = node_status::BaseLink::default();
    let mut last_battery_pct: Option<u8> = None;
    let mut last_display = Instant::now();
    // Set when a finished update is waiting for held punches to be
    // delivered before the restart (punches always win over an update).
    let mut restart_pending = false;

    loop {
        // Firmware update progress from ota.rs's thread → the base.
        while let Ok(event) = ota_rx.try_recv() {
            match event {
                ota::OtaEvent::Progress(progress) => {
                    let report = protocol::encode_ota_report(current.addr, &progress);
                    persistent_log::append(&mut nvs.lock().unwrap(), &report);
                    match radio.send(current.dest, report.as_bytes()) {
                        Ok(()) => log::info!("{} to {:#06x}", report, current.dest),
                        Err(e) => {
                            log::warn!("OTA report failed: {:?}", e);
                            recover_radio(&mut radio, &radio_config);
                        }
                    }
                }
                ota::OtaEvent::ReadyToRestart => {
                    // Punches that arrived during the update (it runs for a
                    // minute or more) live in RAM: deliver them first. The
                    // new image is already marked for boot, so a power cycle
                    // meanwhile lands on it too.
                    log::warn!("new firmware installed — restarting once no punches are held");
                    persistent_log::append(&mut nvs.lock().unwrap(), "ota: installed, restart pending");
                    restart_pending = true;
                }
            }
        }
        // Results of "set SI clock" → the base.
        while let Ok(result) = si_clock_rx.try_recv() {
            let report = protocol::encode_si_clock_report(current.addr, &result);
            persistent_log::append(&mut nvs.lock().unwrap(), &report);
            match radio.send(current.dest, report.as_bytes()) {
                Ok(()) => log::info!("{} to {:#06x}", report, current.dest),
                Err(e) => {
                    log::warn!("SICLOCK report failed: {:?}", e);
                    recover_radio(&mut radio, &radio_config);
                }
            }
        }
        // The master's clock offset while one is connected and measured.
        let si_clock_offset_s = Some(si_offset.load(Ordering::SeqCst))
            .filter(|o| *o != SI_OFFSET_UNKNOWN && si_present.load(Ordering::SeqCst));
        if last_display.elapsed() >= Duration::from_secs(1) {
            last_display = Instant::now();
            display.show(&node_status::StatusView {
                addr: current.addr,
                battery_pct: last_battery_pct,
                si_connected: si_present.load(Ordering::SeqCst),
                base: base_link.clone(),
                now_ms: boot_instant.elapsed().as_millis() as u64,
                si_clock_offset_s,
            });
        }
        if usb.overcurrent() {
            log::warn!("SI master USB power: overcurrent, switched off");
        }
        if restart_pending && punch_queue.is_empty() && pending_punch.is_none() {
            log::warn!("restarting into the new firmware");
            persistent_log::append(&mut nvs.lock().unwrap(), "ota: restarting into new firmware");
            esp_idf_hal::reset::restart();
        }

        match protocol::receive_raw(&mut radio) {
            Ok(Some((src_addr, rssi, bytes))) => {
                let now_ms = boot_instant.elapsed().as_millis() as u64;
                let beacon = protocol::parse_beacon(&bytes);
                let is_beacon = beacon.is_some();
                if let Some((unix_s, quarters)) = beacon {
                    // On air: the payload plus the 2-byte sender prefix.
                    clock::set_from_beacon(unix_s, quarters, radio_config.tx_airtime_us(bytes.len() + 2));
                }
                if src_addr == current.dest || is_beacon {
                    base_link.heard(now_ms, rssi);
                }
                // PACK is binary (see protocol::parse_punch_ack) — checked
                // directly against the raw bytes before any UTF-8
                // conversion, since it's arbitrary binary and a lossy
                // decode would corrupt it. Only once that doesn't match do
                // we assume text, for the remaining (rare) control frames
                // this node understands (VQUERY/CACK).
                if let Some((node, card_id)) = protocol::parse_punch_ack(&bytes) {
                    log::info!("RX from {:#06x} rssi={:?}: PACK node={} card={}", src_addr, rssi, node, card_id);
                    if node == current.addr
                        && pending_punch.as_ref().is_some_and(|p| p.card_id == card_id)
                    {
                        log::info!("PUNCH card {} acked by {:#06x}", card_id, src_addr);
                        pending_punch = None;
                    }
                } else if let Ok(text) = core::str::from_utf8(&bytes) {
                    if let Some(target) = protocol::parse_version_query(text) {
                        if target == current.addr {
                            let report = protocol::encode_version_report(current.addr, VERSION);
                            match radio.send(src_addr, report.as_bytes()) {
                                Ok(()) => log::info!("VERSION to {:#06x}: {}", src_addr, report),
                                Err(e) => {
                                    log::warn!("version query reply failed: {:?}", e);
                                    recover_radio(&mut radio, &radio_config);
                                }
                            }
                        }
                    } else if let Some(target) = protocol::parse_config_query(text) {
                        // Live settings, not a staged settings-mode copy.
                        if target == current.addr {
                            let report = protocol::encode_config_report(current.addr, &[
                                ("addr", current.addr as u64),
                                ("dest", current.dest as u64),
                                ("freq_hz", current.freq_hz as u64),
                                ("sf", current.sf as u64),
                                ("bw_hz", current.bw_hz as u64),
                                ("cr", current.cr as u64),
                                ("sync_word", current.sync_word as u64),
                                ("tx_power_dbm", tx_power_dbm.max(0) as u64),
                                ("hb_interval", heartbeat_interval.as_secs()),
                                ("board", board::ID),
                            ]);
                            match radio.send(src_addr, report.as_bytes()) {
                                Ok(()) => log::info!("CFG to {:#06x}: {}", src_addr, report),
                                Err(e) => {
                                    log::warn!("config query reply failed: {:?}", e);
                                    recover_radio(&mut radio, &radio_config);
                                }
                            }
                        }
                    } else if let Some(target) = protocol::parse_status_query(text) {
                        if target == current.addr {
                            let (battery_reading, _) = battery.read();
                            let queue = punch_queue.len() + pending_punch.is_some() as usize;
                            let report = protocol::encode_status_report(
                                current.addr,
                                battery_reading,
                                Some(si_present.load(Ordering::SeqCst)),
                                queue,
                                boot_instant.elapsed().as_secs(),
                            );
                            match radio.send(src_addr, report.as_bytes()) {
                                Ok(()) => log::info!("STAT to {:#06x}: {}", src_addr, report),
                                Err(e) => {
                                    log::warn!("status query reply failed: {:?}", e);
                                    recover_radio(&mut radio, &radio_config);
                                }
                            }
                        }
                    } else if let Some(frame) = protocol::PingFrame::parse(text) {
                        // Forward or answer a ping on its path; ignore it otherwise.
                        match protocol::ping_action(&frame, current.addr, src_addr, rssi) {
                            protocol::PingAction::Forward { to, frame } | protocol::PingAction::Answer { to, frame } => {
                                let payload = frame.encode();
                                match radio.send(to, payload.as_bytes()) {
                                    Ok(()) => log::info!("ping to {:#06x}: {}", to, payload),
                                    Err(e) => {
                                        log::warn!("ping forward failed: {:?}", e);
                                        recover_radio(&mut radio, &radio_config);
                                    }
                                }
                            }
                            protocol::PingAction::Ignore | protocol::PingAction::Done => {}
                        }
                    } else if let Some(target) = protocol::parse_config_ack(text) {
                        if target == current.addr && config_pending {
                            log::info!("current LoRa mode acked by {:#06x} — keeping it", src_addr);
                            persistent_log::append(&mut nvs.lock().unwrap(), "config verified");
                            config_pending = false;
                        }
                    } else if let Some((target, commander, setting)) = protocol::parse_command(text) {
                        if target == current.addr {
                            use protocol::Setting;
                            log::info!("CMD from {:#06x}: {:?}", src_addr, setting);
                            // Set by Setting::Update; handled after the ack.
                            let mut ota_request: Option<bool> = None;
                            // Set by Setting::SetSiClock; handled after the ack.
                            let mut si_clock_request = false;
                            let applied = match setting {
                                Setting::HeartbeatIntervalSecs(secs) => {
                                    heartbeat_interval = Duration::from_secs(secs as u64);
                                    log::info!("heartbeat interval changed to {}s by command from {:#06x}", secs, src_addr);
                                    true
                                }
                                Setting::TxPowerDbm(requested) => {
                                    let dbm = requested.clamp(*config::TX_POWER_RANGE_DBM.start(), *config::TX_POWER_RANGE_DBM.end());
                                    if dbm != requested {
                                        log::warn!("TX power {}dBm out of range, using {}dBm", requested, dbm);
                                    }
                                    // The commander resends until it sees an ack, so
                                    // the same value can arrive several times — only
                                    // reconfigure and write flash on a real change.
                                    if dbm != tx_power_dbm {
                                        tx_power_dbm = dbm;
                                        radio_config.tx_power_dbm = tx_power_dbm;
                                        recover_radio(&mut radio, &radio_config);
                                        if let Err(e) = config::save_tx_power(&mut nvs.lock().unwrap(), dbm) {
                                            log::warn!("TX power applied but not saved: {:?}", e);
                                        }
                                        log::info!("TX power changed to {}dBm (saved) by command from {:#06x}", dbm, src_addr);
                                    }
                                    true
                                }
                                // Acked below, then started (or refused with an
                                // OTA report) once the ack is on air.
                                Setting::Update { force } => {
                                    ota_request = Some(force);
                                    true
                                }
                                // Acked below, then the SI thread sets the
                                // master and reports SICLOCK.
                                Setting::SetSiClock => {
                                    si_clock_request = true;
                                    true
                                }
                                Setting::SettingsMode(true) => {
                                    settings_mode = Some(current);
                                    log::warn!("entered settings mode (command from {:#06x})", src_addr);
                                    persistent_log::append(&mut nvs.lock().unwrap(), "entered settings mode");
                                    true
                                }
                                Setting::SettingsMode(false) => match settings_mode.take() {
                                    Some(pending) => {
                                        if let Err(e) = pending.save(&mut nvs.lock().unwrap()) {
                                            log::error!("failed to save staged config: {:?}", e);
                                        }
                                        // Ack only after the save actually
                                        // happened, same "acknowledge
                                        // confirms applied" contract as
                                        // every other setting — radio.send()
                                        // is synchronous (blocks until TX
                                        // actually completes), so the ack is
                                        // already on air by the time this
                                        // returns; no artificial pre-reboot
                                        // delay needed the way the Wi-Fi
                                        // portal needs one for its HTTP
                                        // response to flush over TCP first.
                                        let ack = protocol::encode_ack(current.addr, commander, setting);
                                        let _ = radio.send(src_addr, ack.as_bytes());
                                        log::warn!("exiting settings mode, rebooting to apply new config");
                                        persistent_log::append(&mut nvs.lock().unwrap(), "settings mode: config saved, rebooting");
                                        esp_idf_hal::reset::restart();
                                    }
                                    None => {
                                        log::warn!("settings_mode=0 received but node wasn't in settings mode — ignoring");
                                        false
                                    }
                                },
                                // Settings-mode-gated fields: staged into
                                // the pending copy, never applied to the
                                // live radio here — only committed (and
                                // only then reconfigured) via
                                // SettingsMode(false) above. Only accepted
                                // (and acked) while actually in settings
                                // mode with a valid value — see Setting's
                                // doc comment in protocol.rs for why these
                                // specifically can't apply live the way
                                // HeartbeatIntervalSecs/TxPowerDbm do.
                                Setting::Addr(v) => stage_setting(&mut settings_mode, src_addr, |c| c.addr = v),
                                Setting::Dest(v) => stage_setting(&mut settings_mode, src_addr, |c| c.dest = v),
                                Setting::FreqHz(v) => stage_setting(&mut settings_mode, src_addr, |c| c.freq_hz = v),
                                Setting::SyncWord(v) => stage_setting(&mut settings_mode, src_addr, |c| c.sync_word = v),
                                Setting::Sf(v) if (7..=12).contains(&v) => {
                                    stage_setting(&mut settings_mode, src_addr, |c| c.sf = v)
                                }
                                Setting::BwHz(v) if Bandwidth::from_hz(v).is_some() => {
                                    stage_setting(&mut settings_mode, src_addr, |c| c.bw_hz = v)
                                }
                                Setting::Cr(v) if CodingRate::from_denominator(v).is_some() => {
                                    stage_setting(&mut settings_mode, src_addr, |c| c.cr = v)
                                }
                                // Applies any time, like TxPowerDbm. Queued
                                // as a one-punch card readout so it goes out
                                // through the normal PUNCH/PACK path. A
                                // repeat (our ack was lost) is re-acked but
                                // not queued twice.
                                // Ack first (radio.send is synchronous, so it's on
                                // air before the restart), then restart. The
                                // boot VERSION announcement also tells the
                                // commander it happened.
                                Setting::Reboot => {
                                    let ack = protocol::encode_ack(current.addr, commander, setting);
                                    let _ = radio.send(src_addr, ack.as_bytes());
                                    log::warn!("rebooting by command from {:#06x}", src_addr);
                                    persistent_log::append(&mut nvs.lock().unwrap(), "reboot by command");
                                    esp_idf_hal::reset::restart();
                                }
                                Setting::TestPunch { card_id, station, time_s } => {
                                    let key = (card_id, station, time_s);
                                    if !protocol::is_repeat_test_punch(last_test_punch, key) {
                                        punch_queue.push_back(CardReadout {
                                            card_id,
                                            punches: vec![sportident::ControlPunch { station, time_s }],
                                        });
                                        last_test_punch = Some(key);
                                        log::info!("test punch queued: card {} station {} time {} (command from {:#06x})", card_id, station, time_s, src_addr);
                                    }
                                    true
                                }
                                _ => {
                                    log::warn!("rejecting {:?} from {:#06x} — invalid value or not in settings mode", setting, src_addr);
                                    false
                                }
                            };
                            if applied {
                                let ack = protocol::encode_ack(current.addr, commander, setting);
                                match radio.send(src_addr, ack.as_bytes()) {
                                    Ok(()) => log::info!("ACK to {:#06x}: {}", src_addr, ack),
                                    Err(e) => {
                                        log::warn!("failed to ack command: {:?}", e);
                                        recover_radio(&mut radio, &radio_config);
                                    }
                                }
                            }
                            if si_clock_request {
                                use protocol::SiClockResult;
                                // Never write a guess into the master.
                                let refused = if !clock::synced() {
                                    Some(SiClockResult::NotSynced)
                                } else if !si_present.load(Ordering::SeqCst) {
                                    Some(SiClockResult::NoMaster)
                                } else {
                                    None
                                };
                                match refused {
                                    Some(r) => {
                                        let _ = si_clock_tx.send(r);
                                    }
                                    None => {
                                        if settime_tx.send(()).is_err() {
                                            let _ = si_clock_tx.send(SiClockResult::NoMaster);
                                        }
                                    }
                                }
                            }
                            if let Some(force) = ota_request {
                                // Punches always win: never restart with any held.
                                let busy = !punch_queue.is_empty() || pending_punch.is_some() || settings_mode.is_some();
                                let refusal = match &updater {
                                    Some(_) if !ota::Updater::enabled() => Some("disabled"),
                                    None => Some("disabled"),
                                    Some(_) if busy => Some("busy"),
                                    Some(u) => {
                                        if u.start(force, ota_tx.clone()) {
                                            log::info!("firmware update started (force={}) by {:#06x}", force, src_addr);
                                        } else {
                                            log::info!("firmware update already running — ignoring repeat");
                                        }
                                        None
                                    }
                                };
                                if let Some(reason) = refusal {
                                    let _ = ota_tx.send(ota::OtaEvent::Progress(protocol::OtaProgress::Failed(reason)));
                                }
                            }
                        }
                    } else {
                        log::info!("RX from {:#06x} rssi={:?}: {}", src_addr, rssi, text);
                    }
                } else {
                    log::info!("RX from {:#06x} rssi={:?}: <{} bytes, undecodable>", src_addr, rssi, bytes.len());
                }
            }
            Ok(None) => {}
            Err(e) => log::warn!("receive() error: {:?}", e),
        }

        if config_pending {
            if Instant::now() >= config_verify_deadline {
                // No ConfigAck within CONFIG_VERIFY_WINDOW despite retries —
                // the current LoRa mode isn't reaching the base station (or
                // its ack isn't reaching us; either way, this node can't be
                // trusted to stay reachable on it). addr/dest are untouched
                // (see standard_rf()'s doc comment) — only the modem
                // parameters revert.
                //
                // Deliberately NOT saved to NVS — this is a this-boot-only
                // fallback, not a permanent correction. A power cycle loads
                // the original (possibly-fine, possibly-still-bad) value
                // from NVS again and re-runs this same check from scratch,
                // rather than a single bad reading (e.g. a burst of
                // interference right at boot) quietly locking the node onto
                // "standard" forever.
                log::warn!(
                    "no config ack within {}s, reverting LoRa mode to standard for this boot",
                    CONFIG_VERIFY_WINDOW.as_secs()
                );
                persistent_log::append(&mut nvs.lock().unwrap(), "config unverified: reverted to standard (this boot only)");
                current = current.standard_rf();
                radio_config = RadioConfig {
                    freq_hz: current.freq_hz,
                    addr: current.addr,
                    spreading_factor: current.sf,
                    bandwidth: Bandwidth::from_hz(current.bw_hz).unwrap_or(Bandwidth::Khz125),
                    coding_rate: CodingRate::from_denominator(current.cr).unwrap_or(CodingRate::Cr4_5),
                    sync_word: current.sync_word,
                    tx_power_dbm,
                    ..Default::default()
                };
                recover_radio(&mut radio, &radio_config);
                config_pending = false;
            } else if last_config_verify_announce.elapsed() >= CONFIG_VERIFY_RETRY_INTERVAL {
                // Still within the window: give the current config another
                // chance to be heard rather than waiting on the one boot
                // announcement already sent — a single lost packet (either
                // direction) shouldn't by itself trigger a revert.
                last_config_verify_announce = Instant::now();
                let boot_report = protocol::encode_version_report(current.addr, VERSION);
                match radio.send(current.dest, boot_report.as_bytes()) {
                    Ok(()) => log::info!("VERSION (config-verify retry) to {:#06x}: {}", current.dest, boot_report),
                    Err(e) => {
                        log::warn!("config-verify re-announcement failed: {:?}", e);
                        recover_radio(&mut radio, &radio_config);
                    }
                }
            }
        }

        // Same self-check as lora-server's (see Sx127xSpi::verify_config):
        // catches the radio having silently lost its settings, which
        // recover_radio's send-failure path can't — a reset chip still
        // "sends" fine, just on the wrong frequency/SF. About ten register
        // reads over SPI, ~100µs once a minute; no measurable power cost.
        if last_radio_check.elapsed() >= RADIO_CHECK_INTERVAL {
            last_radio_check = Instant::now();
            match board::radio_check(&mut radio) {
                Ok(None) => {}
                Ok(Some(mismatch)) => {
                    log::warn!("radio had lost its settings ({})", mismatch);
                    persistent_log::append(&mut nvs.lock().unwrap(), &std::format!("radio settings lost: {}", mismatch));
                    recover_radio(&mut radio, &radio_config);
                }
                Err(e) => log::warn!("radio self-check failed: {:?}", e),
            }
        }

        if last_heartbeat.elapsed() >= heartbeat_interval {
            last_heartbeat = Instant::now();
            let (battery_reading, battery_temp_c) = battery.read();
            last_battery_pct = battery_reading.map(|(pct, _)| pct);
            let si = si_present.load(Ordering::SeqCst);
            let chip_temp_c = chip_temp.as_ref().and_then(|t| t.read_c());
            let hb_payload = protocol::encode_heartbeat(
                battery_reading, Some(si), chip_temp_c, battery_temp_c, si_clock_offset_s.map(si_clock::clamp_i16),
            );
            hb_attempt += 1;
            match radio.send(current.dest, &hb_payload) {
                Ok(()) => {
                    log::info!(
                        "HB to {:#06x}: battery={} si={}",
                        current.dest,
                        battery_reading.map(|(pct, mv)| std::format!("{}% {}mV", pct, mv)).unwrap_or_else(|| "none".to_string()),
                        si
                    );
                    persistent_log::append(&mut nvs.lock().unwrap(), &std::format!("hb #{}: ok", hb_attempt));
                }
                Err(e) => {
                    log::warn!("HB send failed: {:?}", e);
                    persistent_log::append(&mut nvs.lock().unwrap(), &std::format!("hb #{}: err {:?}", hb_attempt, e));
                    recover_radio(&mut radio, &radio_config);
                }
            }
        }

        while let Ok(readout) = punch_rx.try_recv() {
            log::info!("buffered SI card {} ({} punches)", readout.card_id, readout.punches.len());
            punch_queue.push_back(readout);
        }

        // Stop-and-wait: only one punch outstanding at a time. The next
        // queued punch isn't even attempted until this one is acked.
        if pending_punch.is_none() {
            if let Some(readout) = punch_queue.pop_front() {
                let payload = readout.to_payload(current.addr, current.dest);
                match radio.send(current.dest, &payload) {
                    Ok(()) => {
                        log::info!(
                            "PUNCH to {:#06x}: card={} punches={}",
                            current.dest, readout.card_id, readout.punches.len()
                        );
                        pending_punch = Some(PendingPunch {
                            card_id: readout.card_id, payload, sent_at: Instant::now(), attempts: 1,
                        });
                    }
                    Err(e) => {
                        log::warn!("PUNCH send failed ({:?}), will retry", e);
                        punch_queue.push_front(readout);
                        recover_radio(&mut radio, &radio_config);
                    }
                }
            }
        } else if let Some(p) = &mut pending_punch {
            if p.sent_at.elapsed() >= PUNCH_RETRY_INTERVAL {
                p.attempts += 1;
                p.sent_at = Instant::now();
                match radio.send(current.dest, &p.payload) {
                    Ok(()) => log::info!("PUNCH retry #{} to {:#06x}: card={}", p.attempts, current.dest, p.card_id),
                    Err(e) => {
                        log::warn!("PUNCH retry failed: {:?}", e);
                        recover_radio(&mut radio, &radio_config);
                    }
                }
            }
        }

        std::thread::sleep(Duration::from_millis(50));
    }
}
