# Node firmware for the custom PCB (and the prototype) — design

Date: 2026-12-06. Status: draft for approval.

## Intent

The custom node PCB (`schematics/lora-esp32-s3-node`: ESP32-S3-WROOM-1-N8R2,
Ai-Thinker Ra-01S / SX1268, USB-C with switched SI-master power, MAX17048
fuel gauge + TMP1075 on the power module, Qwiic OLED) needs its own firmware
support, while the prototype nodes (diymore ESP32-S3-Zero + Adafruit RFM96 /
SX1278) **stay in service**. Both must keep working with the same base
station and be updatable over Wi-Fi. The operator wants to see a node's state
at the control on its OLED.

## Goals

1. One build per board — `proto` and `pcb-v1` — from the same source; a
   build without a board feature fails.
2. OTA serves one image per board; a node fetches its own and refuses an
   image built for another board.
3. On `pcb-v1`: an SX1268 radio driver interoperable with the SX1278 nodes
   and base station; SI-master power control; battery % / mV from the
   MAX17048 and battery °C from the TMP1075 in the existing heartbeat fields;
   an OLED status screen.
4. The base station sends a beacon every minute; nodes use it (and any other
   reply from the base) to know whether they can reach the base and how
   strong its signal is — shown on the OLED.

## Non-goals

- Runtime board detection (user chose one image per board).
- OLED on the prototype; a menu or buttons on the OLED.
- Changing lora-server's own radio (stays SX127x on the Pi HAT).
- Using the SX1268's higher TX power beyond what the existing settings allow
  (EU 433 MHz limit stays the operator's responsibility as today).
- Relaying (Project 2), fuel-gauge alerts, TMP1075 alert pin.

## Anti-goals

- A prototype image on a PCB node (or the reverse) installing via OTA.
- A PCB node that can't power the SI master, or that powers USB VBUS while
  a PC is plugged in (back-feeding the PC).
- An SX1268 node whose packets the base station or SX1278 nodes can't
  decode (any radio-parameter mismatch, including sync word and LDRO).
- Beacons that eat the base station's duty cycle (≤ ~1 % airtime).
- Breaking the prototype firmware's behaviour.

## Constraints

- PCB hardware doesn't exist yet: the PCB-specific code is written against
  datasheets and the schematic, compiled here, unit-tested where pure, and
  live-tested by the user when boards arrive.
- esp32-node compiles here (`source ~/export-esp.sh`), can't be flashed here.
- Shared over-air format (sx127x crate): 2-byte big-endian sender address
  prefix + payload; explicit header; CRC on; `Config` fields freq_hz, addr,
  spreading_factor, bandwidth, coding_rate, sync_word, preamble_len,
  tx_power_dbm, crc_on; CAD before every send; RSSI reported per packet.
  SF11/125 kHz needs low-data-rate optimisation (LDRO) — must match the
  SX127x side.
- The firmware drives the radio through `sx127x::LoraRadio`
  (`configure`/`send`/`receive`); `main.rs` is ~1000 lines, mostly shared.
- 0.4.0 (OTA) is not deployed yet, so its file names and `/status.json`
  fields can still change without breaking anything.
- PCB pin map (schematic): LoRa SCK 12, MOSI 11, MISO 13, NSS 10, RST 9 (same
  as the prototype), BUSY 14, DIO1 7; I2C SDA 8, SCL 18 (power module J6 and
  OLED J3 share it); VBUS_DET 4 (PC VBUS present), VBUS_EN 5 (SI-master
  power switch TPS2051C, active high), VBUS_FLT 6 (overcurrent, active low,
  pulled up); native USB on 19/20; UART0 43/44.
- Prototype pin map: as today in `main.rs` and
  `docs/devices/esp32-s3/diymore_esp32-s3_mini_dev_board/wiring.md`
  (battery ADC on IO4, DIO0 on IO7 unused).

## Approaches considered

Board handling:
1. **A `board` module per board, chosen by Cargo feature (chosen).**
   `main.rs` stays shared and calls a small per-board API.
2. Shared library + two firmware binaries — cleaner split but restructures
   all of `main.rs` for little gain.
3. One image with runtime detection — rejected by the user in favour of one
   image per board.

SX1268 driver:
1. **Own `sx126x` crate next to `sx127x` (chosen)** implementing the same
   `LoraRadio` trait, host-tested with mocked SPI like `sx127x`.
2. An existing crates.io driver — async/Embassy or embedded-hal 0.2, and
   would still need our framing; little saved.

Base reachability on the OLED:
1. **Beacon from the base every minute (chosen)** — one frame/min total.
2. Base answers every heartbeat with the RSSI it heard — exceeds the 10 %
   duty cycle at SF11 with ~10 nodes.
3. Only existing replies — no signal at quiet controls.

## Design

### 1. Boards and builds (esp32-node)

- Cargo features `board-proto` and `board-pcb-v1`, exactly one required
  (`compile_error!` otherwise, and if both). `BOARD: &str` = `"proto"` or
  `"pcb-v1"`.
- `src/board/mod.rs` declares the per-board API; `src/board/proto.rs` and
  `src/board/pcb_v1.rs` implement it. The API covers: building the radio
  (`impl LoraRadio`), reading the battery (`Option<(pct, mV)>` + optional
  battery °C), SI-master USB power (prepare before `cp210x::install()`,
  report overcurrent), and the status display (no-op on the prototype).
  `main.rs` keeps its logic and calls these instead of the hard-wired
  `Sx127xSpi` / `BatteryMonitor` / IO4.
- The prototype path behaves exactly as today.
- `VERSION` (const) is unchanged (`<semver>+<sha>`); the board is reported
  separately (§5).

### 2. SX1268 driver (new crate `sx126x`)

- `no_std`, embedded-hal 1.0, same shape as `sx127x`: `Sx126xSpi<SPI, RST,
  BUSY, DELAY>` implementing `sx127x::LoraRadio` with `sx127x::Config` and
  returning `sx127x::ReceivedPacket` (the crate depends on `sx127x` for those
  types).
- Configure: reset; standby (RC); packet type LoRa; DIO2 as RF switch
  (`SetDio2AsRfSwitchCtrl`); regulator per datasheet; calibrate image for
  430–440 MHz; RF frequency; PA config + TX params for `tx_power_dbm`;
  modulation params (SF, BW, CR, LDRO on when symbol time ≥ 16 ms — SF11 and
  SF12 at 125 kHz, matching the SX127x side); packet params (preamble,
  explicit header, payload length, CRC on, standard IQ); sync word registers
  0x0740/0x0741 from the 1-byte SX127x value `0xXY` → `0xX4Y4` (`0x12` →
  `0x14 0x24`); buffer base addresses 0.
- Send: CAD first (same "busy → error" behaviour as `sx127x`), then write
  `[addr_hi, addr_lo, payload…]` and TX with a timeout from the time-on-air;
  waits on BUSY between commands; completion via IRQ status polling over SPI
  (DIO1 is wired and may be used later).
- Receive: continuous RX; on RxDone read the buffer, drop CRC errors, split
  the 2-byte source, RSSI from `GetPacketStatus`.
- Errors mirror `Sx127xError` (SPI, busy timeout, channel busy, payload too
  large, TX timeout).
- Host tests: command bytes for configure (incl. sync word, LDRO, frequency
  word), send framing, receive parsing, CRC error drop, BUSY handling.

### 3. PCB peripherals (board `pcb-v1`)

- **SI-master power:** at boot read VBUS_DET. VBUS present (a PC) → leave
  VBUS_EN low and stay in USB device mode (as the `debug-console` path does;
  no SI reading). No VBUS → set VBUS_EN high, then the existing
  `cp210x::install()` host-mode path. VBUS_FLT low → VBUS_EN low, log it,
  report `si=0`; retry once per heartbeat interval.
- **Battery:** MAX17048 at 0x36 (SOC register → %, VCELL → mV) and TMP1075
  at 0x48 (°C, 1 °C resolution) over I2C on SDA 8 / SCL 18 at 100 kHz.
  Missing device → `None` (no power-module cable = "battery unknown", as the
  heartbeat already supports). Battery °C goes into heartbeat field type 2.
- **I2C bus** shared by the gauge, sensor and OLED; one driver instance.

### 4. Beacon (lora-server → nodes)

- New text frame `BEACON <origin>` sent by lora-server every
  `LORA_BEACON_INTERVAL` seconds (new setting, default 60, 0 = off), from its
  daemon loop like its heartbeat. One short frame ≈ 0.4 s at SF11 → < 1 %
  airtime.
- Nodes (both boards): on `BEACON` — or any frame from their `dest` (the
  base: PACK, CACK, CMD, queries) — record time and RSSI. "Base reachable" =
  heard within 3 × beacon interval (3 min). Old nodes ignore `BEACON` (logged
  as unknown text). Not relayed.
- lora-server logs `BEACON` TX like other frames; nothing else changes on
  the base.

### 5. Board in reports and OTA

- `CFG` reply gains `board=<n>` — a **number**, because every lora-server
  so far (incl. the deployed 0.3.0) rejects a whole `CFG` frame if any value
  isn't an integer: `1` = `proto`, `2` = `pcb-v1` (future boards get the next
  number). Extra keys are accepted; lora-server ≥ 0.4.0 shows the name.
- OTA per board: files `esp32-node-<board>.bin` / `.version` in
  `LORA_FIRMWARE_DIR`; routes `GET /firmware/esp32-node-<board>` and
  `/firmware/esp32-node-<board>.bin` (board validated against `proto`,
  `pcb-v1`; unknown → 404). The version line becomes `<version> <size>
  <sha256> <board>`; the node refuses (`failed verify`) a line whose board
  isn't its own. `/status.json` `firmware` becomes
  `{"proto": {"version": …} | null, "pcb-v1": {…} | null}` (0.4.0 is
  undeployed, so this replaces the single-image shape). The page lists both.
- `deploy.py esp32-node <host>` builds and publishes both images
  (`--features board-proto`, `--features board-pcb-v1`), each with the same
  GIT_SHA; refuses if either fails or exceeds a slot.
- USB flashing docs: `cargo build --release --features board-<x>`.

### 6. OLED (board `pcb-v1`)

- SSD1306 128×64 at 0x3C (most Qwiic modules), probed at boot; absent → no
  display, nothing else changes. Text, 5 short lines, refreshed when a value
  changes and at most once a second:
  ```
  Node 10
  Batt 83%
  SI   connected
  Base OK 12s ago
  Sig  -85 dBm
  ```
  (`Batt --`, `SI  not connected`, `Base not heard` / `Base lost 5m ago`,
  `Sig --` when unknown.)
- Driver: a crate from crates.io for SSD1306 over embedded-hal 1.0 I2C
  (builder picks; `ssd1306` + `embedded-graphics` text) — or a minimal own
  driver if no compatible crate builds for this target.

### 7. Docs and version

Protocol doc: `BEACON`, `board=` in `CFG`, per-board firmware routes and
version line. Node docs: board features, PCB pin map, OLED. Version bump:
MINOR (still unreleased 0.4.0 can carry it — bump to 0.5.0 only if 0.4.0 has
been deployed by then).

## Testing

- `sx126x`: host unit tests with `embedded-hal-mock` (command sequences,
  framing, parsing, errors) — the main safety net before hardware exists.
- esp32-node: release builds for both boards (and the existing feature
  variants on `proto`); pure helpers (sync-word mapping, LDRO rule,
  MAX17048/TMP1075 conversions, reachability rule, OLED line formatting,
  version-line board check) unit-tested on the host.
- lora-server: beacon timing and setting, per-board firmware routes and
  `/status.json` shape, `CFG` with `board=` (tests).
- deploy.py: both images built and published, per-board file names.
- Live (user): prototype unchanged after flashing `board-proto`; when PCBs
  arrive: radio link to the base, battery/temp in heartbeats, SI master
  powered and punches read, OLED lines, PC plugged in → no VBUS output, OTA
  per board.

## Left to the builder

- Exact SX126x command order details and timeouts within the datasheet.
- How `board::` hides types (trait objects vs generics) as long as `main.rs`
  stays shared.
- OLED crate choice and font.
- Whether the beacon reuses lora-server's heartbeat timer code.

## Calls I made (for the user to check)

- Board names `proto` / `pcb-v1`; on the wire `board=1` / `board=2`.
- PC plugged in on a PCB node → device mode, no SI reading (as debug-console).
- Reachable = heard the base within 3 minutes; any base frame counts.
- OLED: SSD1306 at 0x3C only; refresh ≤ 1/s.
- `firmware` in `/status.json` changes shape (safe: 0.4.0 not deployed).
