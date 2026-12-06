# PCB Board Support Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** esp32-node builds for two boards (`proto`, `pcb-v1`) from one source — the PCB build with an SX1268 driver, fuel gauge/temperature, SI-master power control and an OLED status screen — with one OTA image per board and a base-station beacon that tells nodes whether they reach the base.

**Architecture:** A new `no_std` `sx126x` crate implements the existing `sx127x::LoraRadio` trait with the same on-air framing. esp32-node gets Cargo features `board-proto` / `board-pcb-v1` selecting a `board` module that `main.rs` calls for radio, battery, USB power and display; pure helpers live in host-testable modules. lora-server sends `BEACON` frames and serves firmware per board; deploy.py builds and publishes both images.

**Tech Stack:** Rust (no_std embedded-hal 1.0 + embedded-hal-mock for `sx126x`; ESP-IDF std for esp32-node; lora-server as before), Python 3.11 (deploy.py).

**Spec:** `docs/superpowers/specs/2026-12-06-pcb-board-support-design.md`

## Global Constraints

- Boards: names `proto` / `pcb-v1`, wire ids `board=1` / `board=2` (numeric — lora-server ≤ 0.3.0 rejects non-integer `CFG` values). Features `board-proto` / `board-pcb-v1`; exactly one, else `compile_error!`.
- On-air compatibility with SX127x (`sx127x` crate): 2-byte big-endian sender prefix + payload, explicit header, CRC on, standard IQ, same preamble length, LDRO on when symbol time ≥ 16 ms (SF11 and SF12 at 125 kHz), CAD before send. Sync word `0xXY` → registers 0x0740 = `0xX4`, 0x0741 = `0xY4` (`0x12` → `0x14`, `0x24`).
- SX1268 frequency word = `freq_hz * 2^25 / 32_000_000` (433 920 000 Hz → `0x1B1EB851`).
- PCB pins: SCK 12, MOSI 11, MISO 13, NSS 10, RST 9, BUSY 14, DIO1 7; I2C SDA 8 / SCL 18 at 100 kHz; VBUS_DET 4, VBUS_EN 5 (active high), VBUS_FLT 6 (active low). Prototype pins unchanged.
- I2C addresses: MAX17048 0x36, TMP1075 0x48, SSD1306 0x3C.
- Beacon: text frame `BEACON <origin>`, every `LORA_BEACON_INTERVAL` s (default 60, 0 = off); node: base reachable = heard `BEACON` or any frame from its `dest` within 180 s.
- OTA per board: files `esp32-node-<board>.bin` / `.version`; routes `/firmware/esp32-node-<board>` and `/firmware/esp32-node-<board>.bin`; version line `<version> <size> <sha256> <board>`; node refuses another board's line with `failed verify`; `/status.json` `firmware` = `{"proto": {"version"}|null, "pcb-v1": {...}|null}`.
- OLED lines (exact text): `Node <n>`, `Batt <p>%` / `Batt --`, `SI   connected` / `SI   not connected`, `Base OK <age>` / `Base lost <age>` / `Base not heard`, `Sig <rssi> dBm` / `Sig --`; ages `<n>s` under 60 s, `<n>m` under 60 min, else `<n>h`.
- Version stays `0.4.0` (not deployed yet; this rides along).
- esp32-node builds with `cd esp32-node && source ~/export-esp.sh && cargo build --release --features board-<x>`; it can't be flashed here. Pure node modules are host-tested with `rustc --edition 2021 --test` (harness `$CLAUDE_JOB_DIR/tmp/nodetest.sh`, extend it with new modules).
- Commits end with the session's attribution lines.

## Review Focus

1. A single wrong SX1268 parameter silently breaks the link (sync word, LDRO, CRC, header, IQ, preamble, frequency word) — Task 1's `configure_command_bytes` test pins every byte.
2. A PCB node with a PC plugged in must never drive VBUS_EN (back-feeding the PC) — Task 2's `usb_role` test; Task 4 calls it before touching VBUS_EN.
3. A version line from another board or the old 3-token format must be refused, and an unknown board in a firmware URL must 404 — Task 2 and Task 5 tests.
4. No power-module cable / no OLED / no gauge: battery shows unknown, display skipped, no panic — Task 2 formatting tests cover `None`; Task 4 maps every I2C error to `None`.
5. `LORA_BEACON_INTERVAL=0` sends nothing; a `BEACON` from another base must not be treated as a node — Task 5 tests.

---

### Task 1: `sx126x` crate (SX1268 driver)

**Files:**
- Create: `sx126x/Cargo.toml`, `sx126x/src/lib.rs`
- Modify: root `Cargo.toml` (add `sx126x` to workspace members)

**Interfaces:**
- Produces: `pub struct Sx126xSpi<SPI, RST, BUSY, D>`; `pub fn new(spi: SPI, reset: RST, busy: BUSY, delay: D) -> Self` (SPI: `embedded_hal::spi::SpiDevice`, RST: `OutputPin`, BUSY: `InputPin`, D: `DelayNs`); `impl sx127x::LoraRadio` (`type Error = Sx126xError<..>`); `pub fn sync_word_regs(sx127x_sync: u8) -> [u8; 2]`; `pub fn ldro(sf: u8, bandwidth: sx127x::Bandwidth) -> bool`; `pub fn freq_word(freq_hz: u32) -> u32`. Errors: `Spi(E)`, `Pin`, `BusyTimeout`, `ChannelBusy`, `PayloadTooLarge { len, max }`, `TxTimeout`. Depends on `sx127x` (path) for `Config`, `Bandwidth`, `CodingRate`, `LoraRadio`, `ReceivedPacket`; dev-dep `embedded-hal-mock` 0.10 `eh1` like sx127x.

- [ ] **Step 1: Write failing tests** in `sx126x/src/lib.rs`:
  - `sync_word_mapping`: `sync_word_regs(0x12) == [0x14, 0x24]`, `sync_word_regs(0x34) == [0x34, 0x44]`.
  - `ldro_rule`: true for (11, Khz125), (12, Khz125); false for (10, Khz125), (11, Khz250), (7, Khz125).
  - `frequency_word`: `freq_word(433_920_000) == 0x1B1EB851`.
  - `configure_command_bytes` (mock SPI; BUSY mock always low): for `Config::default()` with `addr: 10, spreading_factor: 11` the transaction list contains, in order, SetStandby `[0x80, 0x00]`, SetPacketType `[0x8A, 0x01]`, SetDio2AsRfSwitchCtrl `[0x9D, 0x01]`, CalibrateImage `[0x98, 0x6B, 0x6F]`, SetRfFrequency `[0x86, 0x1B, 0x1E, 0xB8, 0x51]`, SetModulationParams `[0x8B, 11, 0x04, 0x01, 0x01]`, SetPacketParams `[0x8C, pre_hi, pre_lo, 0x00, 0xFF, 0x01, 0x00]` (preamble from `Config::default()`), WriteRegister sync `[0x0D, 0x07, 0x40, 0x14, 0x24]`, SetBufferBaseAddress `[0x8F, 0x00, 0x00]`. (Other commands — regulator, PA config, TX params, DIO IRQ params — may sit between them; assert the order of these.)
  - `send_frames_address_prefix`: `send(1, b"hi")` after configure with addr 10 writes buffer `[0x0E, 0x00, 0x00, 0x0A, b'h', b'i']`, then SetTx; IRQ status TxDone returns Ok.
  - `send_refuses_busy_channel`: CAD reports CadDetected → `Err(ChannelBusy)`, no WriteBuffer.
  - `send_rejects_oversize`: 241-byte payload → `PayloadTooLarge { len: 241, max: 240 }` (same limit as sx127x's `send`; prefix + payload ≤ 242 fits the 255-byte buffer).
  - `receive_splits_source_and_rssi`: IRQ RxDone, RxBufferStatus len 5 start 0, buffer `[0x00, 0x0C, 1, 2, 3]`, PacketStatus RssiPkt byte 170 → `Some(ReceivedPacket { src_addr: 12, rssi: Some(-85), payload: [1,2,3] })`.
  - `receive_drops_crc_error`: IRQ RxDone|CrcErr → `Ok(None)` and IRQ cleared.
  - `busy_timeout`: BUSY stuck high → `Err(BusyTimeout)`.
- [ ] **Step 2:** `cargo test -p sx126x` → FAIL (crate items missing).
- [ ] **Step 3:** Implement per the SX1261/2/8 datasheet (opcodes as in the tests; RSSI = −raw/2; PA config and TX params from the datasheet's SX1268 table for `tx_power_dbm` 2–20, ramp 200 µs; apply the datasheet §15 TX-clamp workaround; wait for BUSY low before every command with a bounded poll; TX/CAD timeouts from time-on-air like sx127x).
- [ ] **Step 4:** `cargo test -p sx126x` → PASS; `cargo test` at root still PASS.
- [ ] **Step 5:** Commit `feat(sx126x): SX1268 driver behind the LoraRadio trait`.

### Task 2: esp32-node pure helpers (host-tested)

**Files:**
- Modify: `esp32-node/src/ota_meta.rs`, `esp32-node/src/protocol.rs`
- Create: `esp32-node/src/node_status.rs` (no ESP-IDF imports)
- Modify: `$CLAUDE_JOB_DIR/tmp/nodetest.sh` (add `node_status`)

**Interfaces:**
- Produces:
  - `ota_meta::VersionLine` gains `pub board: String`; `parse_version_line` requires exactly 4 tokens (board non-empty).
  - `protocol::parse_beacon(s: &str) -> Option<u16>` (`BEACON <origin>`); `encode_config_report` unchanged — callers add `("board", id)`.
  - `node_status::BaseLink { last_heard: Option<u64>, rssi: Option<i16> }` (times in ms since boot); `fn heard(&mut self, now_ms: u64, rssi: Option<i16>)`; `fn reachable(&self, now_ms: u64) -> bool` (≤ 180 000 ms).
  - `node_status::usb_role(vbus_present: bool) -> UsbRole` with `enum UsbRole { Device, Host }`.
  - `node_status::max17048_soc_pct(raw: u16) -> u8` (high byte, clamped 100), `max17048_vcell_mv(raw: u16) -> u16` (raw × 78.125 µV), `tmp1075_c(raw: u16) -> i8` (12-bit left-aligned, 0.0625 °C/LSB, rounded).
  - `node_status::StatusView { addr: u16, battery_pct: Option<u8>, si_connected: bool, base: BaseLink, now_ms: u64 }`; `fn oled_lines(v: &StatusView) -> [String; 5]` (exact text in Global Constraints).

- [ ] **Step 1: Write failing tests** (in each module's `#[cfg(test)]`):
  - ota_meta: valid 4-token line parses with `board == "pcb-v1"`; the old 3-token line → None; 5 tokens → None.
  - protocol: `parse_beacon("BEACON 1") == Some(1)`; `"BEACON"`, `"BEACON x"`, `"BEACON 1 2"` → None.
  - node_status: `usb_role(true) == Device`, `usb_role(false) == Host`; `max17048_soc_pct(0x5380) == 83`, `max17048_soc_pct(0x6500) == 100`; `max17048_vcell_mv(0xC800) == 4000` (51200 × 78.125 µV); `tmp1075_c(0x1900) == 25`, `tmp1075_c(0xE700) == -25`; reachability: heard at 0 → reachable at 180 000, not at 180 001, never heard → false; `oled_lines` for addr 10, 83 %, SI on, heard 12 s ago at −85 → `["Node 10","Batt 83%","SI   connected","Base OK 12s","Sig -85 dBm"]`; all unknown/never heard → `["Node 10","Batt --","SI   not connected","Base not heard","Sig --"]`; heard 5 min ago → line 4 `Base lost 5m`.
- [ ] **Step 2:** `$CLAUDE_JOB_DIR/tmp/nodetest.sh` → FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Host tests PASS.
- [ ] **Step 5:** Commit `feat(esp32-node): board-aware version line, beacon parse, node status helpers`.

### Task 3: esp32-node board split (prototype behaviour unchanged)

**Files:**
- Create: `esp32-node/src/board/mod.rs`, `esp32-node/src/board/proto.rs`, `esp32-node/src/board/pcb_v1.rs` (stub: `compile_error!("pcb-v1 not implemented yet")` removed in Task 4)
- Modify: `esp32-node/Cargo.toml` (features `board-proto`, `board-pcb-v1`, dependency `sx126x = { path = "../sx126x" }`), `esp32-node/src/main.rs`, `esp32-node/src/ota.rs` (URL per board, board check)

**Interfaces:**
- Consumes: Task 2 (`VersionLine.board`, `parse_beacon`, `BaseLink`).
- Produces (`board` module, both boards):
  - `pub const NAME: &str` (`"proto"`/`"pcb-v1"`), `pub const ID: u64` (1/2).
  - `pub type Radio: LoraRadio` (proto: `Sx127xSpi<…>`); `pub fn radio(spi2, pins…) -> anyhow::Result<Radio>` taking the shared SPI pins and whatever the board needs.
  - `pub struct Battery`; `fn read(&mut self) -> (Option<(u8, u16)>, Option<i8>)` (pct/mV, battery °C).
  - `pub struct UsbPower`; `fn enable_host_power(&mut self) -> bool` (false = stay in device mode); `fn overcurrent(&mut self) -> bool`.
  - `pub struct Display`; `fn show(&mut self, v: &node_status::StatusView)` (proto: no-op).
  - A single `board::Peripherals`-style constructor taking `Peripherals` pieces is fine; the exact split is the builder's.

- [ ] **Step 1:** Add the features and the `compile_error!` for none/both; `cargo build --release` (no feature) → FAIL with the board message.
- [ ] **Step 2:** Move the prototype's radio construction, `BatteryMonitor` and the existing USB host path into `board/proto.rs` behind the API; `main.rs` uses `board::…` only. `CFG` reply adds `("board", board::ID)`. Main loop: `BaseLink::heard` on `BEACON` and on any frame whose source is `current.dest`; call `display.show` when values change, at most once a second. ota.rs: URL `{BASE_URL}/firmware/esp32-node-{board::NAME}`, `meta.board != board::NAME` → `Err("verify")`.
- [ ] **Step 3:** `cargo build --release --features board-proto` → builds, no new warnings; also with `board-proto,debug-console` and `board-proto,wifi-config-portal`. Host tests still PASS.
- [ ] **Step 4:** Commit `refactor(esp32-node): per-board module, prototype unchanged`.

### Task 4: esp32-node `pcb-v1` board

**Files:**
- Modify: `esp32-node/src/board/pcb_v1.rs`, `esp32-node/Cargo.toml` (OLED crate: `ssd1306` + `embedded-graphics`, versions compatible with embedded-hal 1.0 / esp-idf-hal 0.45 — or a minimal own SSD1306 text driver if those don't build)

**Interfaces:**
- Consumes: Task 1 (`Sx126xSpi`), Task 2 (`usb_role`, conversions, `oled_lines`), Task 3 (board API).

- [ ] **Step 1:** Implement: radio = `Sx126xSpi` on the shared SPI with BUSY 14 (input), RST 9; I2C master on 8/18 @ 100 kHz shared (e.g. `RefCell`/`Mutex` wrapper) by gauge, TMP1075 and OLED; every I2C error → `None`/skip, never panic; `UsbPower`: read VBUS_DET via `usb_role`, Device → never set VBUS_EN; Host → VBUS_EN high; `overcurrent()` = VBUS_FLT low → VBUS_EN low; Display: probe 0x3C at boot, absent → no-op.
- [ ] **Step 2:** main.rs: on `UsbRole::Device` skip `cp210x::install()` (like `debug-console`), log `PC on USB: staying in device mode`; check `overcurrent()` once per heartbeat interval (re-enable once per interval if cleared) and report `si=0` while off.
- [ ] **Step 3:** `cargo build --release --features board-pcb-v1` → builds, no warnings; `board-proto` still builds; host tests PASS. Image size < 0x1F0000 for both (`espflash save-image`).
- [ ] **Step 4:** Commit `feat(esp32-node): pcb-v1 board — SX1268, fuel gauge, SI power, OLED`.

### Task 5: lora-server — beacon, per-board firmware, board name

**Files:**
- Modify: `lora-server/src/protocol.rs` (`Frame::Beacon`), `lora-server/src/args.rs` (`beacon_interval`), `lora-server/src/backend.rs` (`DaemonIdentity.beacon_interval`, send loop, all test constructors), `lora-server/src/firmware.rs`, `lora-server/src/web.rs`, `lora-server/src/page.html`, `lora-server/src/tui_view.rs`

**Interfaces:**
- Produces: `Frame::Beacon { origin: u16 }` (`BEACON <origin>`); `Args.beacon_interval: u64` (`#[arg(long, env = "LORA_BEACON_INTERVAL", default_value_t = 60)]`); `DaemonIdentity { …, beacon_interval: u64 }`; `firmware::BOARDS: [&str; 2] = ["proto", "pcb-v1"]`; `firmware::load(dir: &Path, board: &str) -> Option<FirmwareMeta>` (`FirmwareMeta.board`, 4-token line, board must match the file's board); `firmware::board_name(id: &str) -> Option<&'static str>` (`"1"`→`proto`, `"2"`→`pcb-v1`).

- [ ] **Step 1: Write failing tests:**
  - protocol: `Frame::parse("BEACON 1") == Some(Frame::Beacon { origin: 1 })`, roundtrip; `"BEACON"`, `"BEACON x"` → None.
  - backend: `beacon_sent_every_interval` (identity with `beacon_interval: 1` → log `TX 65535 BEACON 2` at least twice within 2.5 s); `beacon_off_when_zero` (none in 1.5 s); `beacon_from_other_base_is_ignored` (incoming `BEACON 5` creates no node entry).
  - firmware: 4-token line loads for its board; a `pcb-v1` line in `esp32-node-proto.version` → None; 3-token line → None.
  - web: `/firmware/esp32-node-proto(.bin)` and `-pcb-v1` serve their own files (with an update in progress); `/firmware/esp32-node-x` → 404; `/firmware/esp32-node` (old path) → 404; `/status.json` `firmware == {"proto": {"version": "0.4.0+a"}, "pcb-v1": null}`.
  - tui_view: a `config` with `board: "2"` → the config line contains `board pcb-v1`.
- [ ] **Step 2:** `cargo test -p lora-server` → new tests FAIL.
- [ ] **Step 3:** Implement (beacon sent with `radio.send(0xFFFF, …)` and logged like other TX; `Frame::Beacon` received → ignored apart from the log line); page lists "Node firmware to install" per board and shows `board` in the config line.
- [ ] **Step 4:** `cargo test` at root → PASS; clippy no new warnings.
- [ ] **Step 5:** Commit `feat(lora-server): base beacon and per-board node firmware`.

### Task 6: deploy.py — build and publish both images

**Files:**
- Modify: `scripts/deploy.py`, `scripts/test_deploy.py`

**Interfaces:**
- Consumes: Task 5 file names / version line.
- Produces: `NODE_BOARDS = ("proto", "pcb-v1")`; `firmware_version_line(version, image, board) -> str` (4 tokens); `build_firmware_image(sha: str, board: str) -> bytes` (`--features board-<board>`); `publish_firmware_commands(tmp_dir, firmware_dir, board) -> list[str]` (files `esp32-node-<board>.bin/.version`); `deploy_firmware(..., build: Callable[[str, str], bytes])` builds every board with one sha, refuses if any image exceeds the slot, skips a board whose line is already published.

- [ ] **Step 1: Update/add tests:** version line has 4 tokens ending in the board; `build` called once per board with the same sha (`[("a1b2c3d4","proto"),("a1b2c3d4","pcb-v1")]`); a too-big `pcb-v1` image refuses before anything is copied; publish commands per board write `.bin` before `.version`; already-published `proto` + new `pcb-v1` → only `pcb-v1` copied.
- [ ] **Step 2:** `uv run --with pytest pytest -q scripts/test_deploy.py` → new tests FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Tests PASS; run the real `build_firmware_image(git_sha(), b)` for both boards once → two images, each < 0x1F0000.
- [ ] **Step 5:** Commit `feat(deploy): build and publish esp32-node images per board`.

### Task 7: Docs

**Files:**
- Modify: `docs/protocols/lora_online_control_protocol.md` (BEACON, `board=` in CFG, per-board routes/line/status), `docs/devices/esp32-s3/ota-updates.md` (build/flash with `--features board-<x>`, per-board publishing)
- Create: `docs/devices/esp32-s3/pcb-v1.md` (pin map, SI-power rules incl. PC-on-USB, battery/temperature sources, OLED lines, what to check on first power-up)

- [ ] **Step 1:** Write the docs.
- [ ] **Step 2:** Full check: `cargo test` (root), `cargo test -p sx126x`, deploy tests, node host tests, both esp32-node builds → all PASS.
- [ ] **Step 3:** Commit `docs: PCB board, beacon and per-board firmware`.
