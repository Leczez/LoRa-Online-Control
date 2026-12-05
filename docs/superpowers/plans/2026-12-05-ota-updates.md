# Node Firmware Updates over Wi-Fi Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A LoRa command makes an esp32-node fetch newer firmware from lora-server over home Wi-Fi, install it into a spare flash slot and restart, with rollback and progress shown in lora-tui and on the lora-server page.

**Architecture:** lora-server serves the published firmware (`/firmware/esp32-node`, `/firmware/esp32-node.bin`) from `LORA_FIRMWARE_DIR` and sends `CMD <n> <me> update=1|force`; the node acks, runs the update in a worker thread (Wi-Fi → version line → streamed download into the OTA slot → restart) and reports `OTA <origin> <state> [detail]` frames through its main loop; its boot `VERSION` confirms success. `deploy.py esp32-node <host>` builds and publishes the image.

**Tech Stack:** Rust (lora-server: tiny_http, serde_json, ratatui; esp32-node: esp-idf-svc 0.51 / ESP-IDF v5.3.1, espflash), Python 3.11 (deploy.py, pytest via uv).

**Spec:** `docs/superpowers/specs/2026-12-05-ota-updates-design.md`

## Global Constraints

- Wire: trigger `update=1` / `update=force` (a `Setting` in the apply-immediately tier); progress `OTA <origin> checking`, `OTA <origin> uptodate <version>`, `OTA <origin> downloading <version>`, `OTA <origin> failed <reason>` with reason ∈ `disabled busy wifi server download verify timeout`.
- Version line (file `esp32-node.version` and `GET /firmware/esp32-node` body): one line `<version> <size> <sha256-hex>`, version = `<VERSION>+<git describe --always --dirty=.dirty --abbrev=8>` exactly like the node's `VERSION` const.
- Newer = SemVer 2.0.0 precedence with build metadata (`+…`) ignored; not newer and not forced → `uptodate`.
- Node refuses with `failed busy` when the punch queue (queued + awaiting ack) is non-empty or settings mode is active — **even when forced**; a second `update` while one runs is acked and ignored.
- Every node failure path stops Wi-Fi and keeps the running firmware; whole attempt capped at 3 min; Wi-Fi join 20 s per network.
- Partition table (4 MB, both boards): `nvs` 0x9000/0x6000, `otadata` 0xF000/0x2000, `phy_init` 0x11000/0x1000, `ota_0` 0x20000/0x1F0000, `ota_1` 0x210000/0x1F0000. Slot size 0x1F0000 = 2031616 bytes.
- Build-time node settings from git-ignored `esp32-node/ota.env` or the environment: `OTA_WIFI_SSID`, `OTA_WIFI_PASS`, `OTA_WIFI_SSID2`, `OTA_WIFI_PASS2`, `OTA_BASE_URL` (default `http://lora-base-station.local:8082`). No SSID → node answers `failed disabled`.
- lora-server setting `LORA_FIRMWARE_DIR`, default `/var/lib/lora-server/firmware`; files `esp32-node.bin`, `esp32-node.version`.
- `/status.json` changes are additive only: top-level `firmware` (`{"version": …}` or null), per node `update` (`{state, detail, target_version, secs_ago}` or null). Update states: `requested acked checking downloading updated uptodate rolled_back failed no_answer`.
- ESP32 firmware cannot be built here: node code is verified by host tests of pure modules (`rustc --edition 2021 --test` on copies in `$CLAUDE_JOB_DIR/tmp`) and by the user's build/flash/live test.
- SemVer: this is a new feature → bump MINOR (`0.3.0` → `0.4.0`) in its own commit `chore: bump version to 0.4.0`.
- Commits end with the session's attribution lines.

## Review Focus

1. Pre-release and dirty versions: `0.4.0-rc.1` must count as older than `0.4.0`, and `0.4.0+abc.dirty` equal to `0.4.0+def` — pinned in Task 6 (`is_newer_*` tests).
2. A node that restarts mid-update without reaching `downloading` (crash, power loss) must not stay "checking" forever — VERSION while `acked`/`checking` → `failed` with detail `restarted`; pinned in Task 2.
3. "Update all" with no known nodes, and `/update` with a bad address — must answer 400 with a message, not send anything; pinned in Task 4.
4. No firmware published (empty or missing `LORA_FIRMWARE_DIR`, or a `.version` file that doesn't parse) — routes 404, `firmware: null`, no panic; pinned in Task 4.
5. A deploy replacing the files while a node downloads — deploy writes `.bin` then `.version`, each via temp file + rename, so a reader never sees a half-written file (the node's SHA-256 check catches a bin/version mismatch); pinned in Task 8.

---

### Task 1: lora-server protocol — `update` setting and `OTA` frame

**Files:**
- Modify: `lora-server/src/protocol.rs` (`Setting` ~36-118, `Frame` ~122-185, `Frame::encode`/`parse` ~270-395, tests)

**Interfaces:**
- Produces: `Setting::Update { force: bool }`; `pub enum OtaProgress { Checking, UpToDate(String), Downloading(String), Failed(String) }`; `Frame::Ota { origin: u16, progress: OtaProgress }`; `pub const OTA_FAIL_REASONS: [&str; 7]`.

- [ ] **Step 1: Write failing tests** in `protocol.rs` tests:

```rust
#[test]
fn update_setting_roundtrip() {
    assert_eq!(Setting::parse("update=1"), Some(Setting::Update { force: false }));
    assert_eq!(Setting::parse("update=force"), Some(Setting::Update { force: true }));
    assert_eq!(Setting::Update { force: false }.encode(), "update=1");
    assert_eq!(Setting::Update { force: true }.encode(), "update=force");
    assert_eq!(Setting::parse("update=0"), None);
}

#[test]
fn ota_frames_roundtrip() {
    for s in ["OTA 10 checking", "OTA 10 uptodate 0.4.0+a1b2c3d4", "OTA 10 downloading 0.4.1+deadbeef.dirty", "OTA 10 failed wifi"] {
        assert_eq!(Frame::parse(s).unwrap().encode(), s);
    }
    assert_eq!(Frame::parse("OTA 10 failed wifi"), Some(Frame::Ota { origin: 10, progress: OtaProgress::Failed("wifi".into()) }));
}

#[test]
fn malformed_ota_frames_rejected() {
    for s in ["OTA x checking", "OTA 10", "OTA 10 checking extra", "OTA 10 uptodate", "OTA 10 downloading",
              "OTA 10 failed", "OTA 10 failed meteor", "OTA 10 dancing", "OTA 10 uptodate a b"] {
        assert_eq!(Frame::parse(s), None, "{s}");
    }
}
```

- [ ] **Step 2:** `cargo test -p lora-server protocol::` → FAIL to compile (missing `Setting::Update`, `OtaProgress`, `Frame::Ota`).
- [ ] **Step 3:** Implement: `Setting::Update { force }` (doc comment: apply-immediately, node acks then updates in the background, see the spec), `OtaProgress`, `Frame::Ota`, `OTA_FAIL_REASONS = ["disabled","busy","wifi","server","download","verify","timeout"]`. Parse requires exactly the token count per state and a reason from the list.
- [ ] **Step 4:** `cargo test -p lora-server` → all PASS (fix any exhaustive `match` on `Setting`/`Frame` elsewhere: `Setting::Update` and `Frame::Ota` are ignored by relay code paths unless handled in Task 3).
- [ ] **Step 5:** Commit `feat(lora-server): update setting and OTA progress frame`.

### Task 2: lora-server state — per-node update tracking

**Files:**
- Modify: `lora-server/src/daemon_state.rs`

**Interfaces:**
- Consumes: `OtaProgress` (Task 1).
- Produces:
  - `pub enum UpdateState { Requested, Acked, Checking, Downloading, Updated, UpToDate, RolledBack, Failed, NoAnswer }` with `as_str()` returning the Global Constraints names.
  - `pub struct UpdateStatus { pub state: UpdateState, pub detail: Option<String>, pub target_version: Option<String>, pub at: SystemTime }`; `NodeStatus.update: Option<UpdateStatus>`.
  - `DaemonState::set_update(&mut self, node: u16, state: UpdateState)` (keeps `target_version`, clears `detail`).
  - `DaemonState::record_ota(&mut self, node: u16, progress: &OtaProgress)`.
  - `DaemonState::update_version_seen(&mut self, node: u16, version: &str)` — called on every `VersionReport`.

- [ ] **Step 1: Write failing tests:**
  - `record_ota_moves_states`: `Checking` → state `checking`; `Downloading("0.4.1+x")` → `downloading`, `target_version == Some("0.4.1+x")`; `UpToDate("0.4.0+y")` → `uptodate`, detail `Some("0.4.0+y")`; `Failed("wifi")` → `failed`, detail `Some("wifi")`; works for a node never seen before (entry created).
  - `version_after_download_marks_updated_or_rolled_back`: after `Downloading("0.4.1+x")`, `update_version_seen(10, "0.4.1+x")` → `updated`; separately after `Downloading("0.4.1+x")`, `update_version_seen(10, "0.4.0+old")` → `rolled_back`.
  - `version_while_acked_or_checking_marks_failed_restarted`: state `Acked` or `Checking` then `update_version_seen` → `failed`, detail `Some("restarted")`.
  - `version_in_other_states_changes_nothing`: `UpToDate`, `Failed`, `Updated`, `None` stay as they were.
- [ ] **Step 2:** `cargo test -p lora-server daemon_state` → FAIL to compile.
- [ ] **Step 3:** Implement the types and three methods.
- [ ] **Step 4:** `cargo test -p lora-server` → PASS.
- [ ] **Step 5:** Commit `feat(lora-server): track node firmware update progress`.

### Task 3: lora-server daemon loop — `UPDATE` command, acks, `OTA` and `VERSION`

**Files:**
- Modify: `lora-server/src/backend.rs` (command dispatch next to `REBOOT ` ~854, retry give-up ~955, `Frame::Ack` ~1246, new `Frame::Ota` arm, `Frame::VersionReport` ~1285, tests ~2551)

**Interfaces:**
- Consumes: Tasks 1–2.
- Produces daemon command strings `UPDATE <addr>`, `UPDATE <addr> force`, `UPDATE all`, `UPDATE all force` (used by Task 4).

- [ ] **Step 1: Write failing tests** (pattern of `version_report_completes_pending_reboot`, using `run_loop_with` / `wait_for_log` / `packet`):
  - `update_command_sends_cmd_and_tracks_ack`: send `"UPDATE 10"` → log line `TX 1 CMD 10 2 update=1`, state `requested`; push `packet(10, "ACK 10 2 update=1")` → `acked`; no resend after `CMD_RETRY_INTERVAL`.
  - `update_force_wire`: `"UPDATE 10 force"` → `TX 1 CMD 10 2 update=force`.
  - `update_all_sends_to_every_known_node`: pre-record heartbeats for 10 and 11, `"UPDATE all"` → both CMD lines logged.
  - `ota_frames_and_version_complete_update`: after `UPDATE 10` + ack, push `OTA 10 checking`, `OTA 10 downloading 0.4.1+x`, `VERSION 10 0.4.1+x` → state `updated`; log contains `OTARX 10 downloading 0.4.1+x`.
  - No end-to-end no-answer test (it would wait `CMD_MAX_ATTEMPTS` × `CMD_RETRY_INTERVAL` = 25 s, and reboot's identical path has none either): the give-up branch sets `NoAnswer` for `Setting::Update { .. }` next to the existing `Setting::Reboot` line — the reviewer checks it there.
  - `version_clears_pending_update_retry`: `UPDATE 10`, no ack, then `VERSION 10 0.4.1+x` → no further `update=1` sends after `CMD_RETRY_INTERVAL`.
- [ ] **Step 2:** `cargo test -p lora-server backend::` → new tests FAIL.
- [ ] **Step 3:** Implement in `backend.rs`: parse `UPDATE` (`all` = keys of `state.nodes`, sorted; invalid → `log::error!`), `set_update(.., Requested)`, `send_command_frame` + `PendingCommand` per node; on give-up `NoAnswer`; on matching `Ack` → `Acked`; new `Frame::Ota { origin, progress }` arm → `record_ota` + `log_event("OTARX <origin> <rest of frame>")` (forward when `relay`, like `VersionReport`); in `VersionReport` also drop pending `Setting::Update` for that origin and call `update_version_seen`.
- [ ] **Step 4:** `cargo test -p lora-server` → PASS.
- [ ] **Step 5:** Commit `feat(lora-server): UPDATE command and OTA progress handling`.

### Task 4: lora-server HTTP — firmware routes, `/update`, status fields

**Files:**
- Create: `lora-server/src/firmware.rs`
- Modify: `lora-server/src/args.rs` (new arg), `lora-server/src/main.rs` or `lib.rs` (`mod firmware;`), `lora-server/src/backend.rs:~330` (WebContext construction), `lora-server/src/web.rs` (`WebContext`, routes, `/status.json` views, tests), `compose/lora-server.yml` only if the firmware dir needs a mount (it is under the existing `/var/lib/lora-server` volume — expect no change)

**Interfaces:**
- Produces:
  - `pub struct FirmwareMeta { pub version: String, pub size: u64, pub sha256: String }`
  - `pub fn parse_version_line(line: &str) -> Option<FirmwareMeta>` (3 tokens, size u64, sha256 = 64 lowercase hex)
  - `pub fn load(dir: &Path) -> Option<FirmwareMeta>` (reads `esp32-node.version`; None if missing/unparseable, or if `esp32-node.bin`'s length ≠ size)
  - `Args.firmware_dir: String` (`#[arg(long, env = "LORA_FIRMWARE_DIR", default_value = "/var/lib/lora-server/firmware")]`); `WebContext.firmware_dir: Option<PathBuf>` (None in tests that don't care).
  - Routes: `GET /firmware/esp32-node` → 200 text `<version> <size> <sha256>\n` / 404; `GET /firmware/esp32-node.bin` → 200 `application/octet-stream` streamed with `Content-Length` / 404; `POST /update` form `addr=<n>|all`, optional `force=1` → sends `UPDATE …`.

- [ ] **Step 1: Write failing tests:**
  - firmware.rs: `parse_version_line_accepts_valid` (`"0.4.0+a1b2c3d4 669856 <64 hex>"`), `parse_version_line_rejects_bad` (2 tokens, non-numeric size, 63-hex sha, uppercase hex), `load_requires_matching_bin_size` (tempdir: correct → Some; bin truncated → None; no files → None).
  - web.rs (real server, like the existing route tests): `firmware_routes_serve_published_build` (both routes 200, body bytes equal the file, `Content-Length` set); `firmware_routes_404_without_build` (empty dir and `firmware_dir: None`); `status_json_firmware_field` (`"firmware": {"version": "0.4.0+a1b2c3d4"}` with a build, `"firmware": null` without); `update_route_sends_command` table: `addr=10` → `UPDATE 10`, `addr=10&force=1` → `UPDATE 10 force`, `addr=all` → `UPDATE all` (with node 10 known); `update_route_rejects` `addr=x` → 400, `addr=all` with no known nodes → 400 body `no known nodes`; `status_json_node_update_field` (`"update": null` by default; after `set_update(10, Requested)` → `"state": "requested"`).
- [ ] **Step 2:** `cargo test -p lora-server` → new tests FAIL.
- [ ] **Step 3:** Implement `firmware.rs`, the arg, `WebContext.firmware_dir`, routes (`Response::from_file` for the bin), `/update` (reuse `addr_command`'s address parsing; `all` checks `state.nodes` non-empty), and `UpdateView { state, detail, target_version, secs_ago }` in the node view.
- [ ] **Step 4:** `cargo test -p lora-server` → PASS; `cargo clippy -p lora-server` → no new warnings.
- [ ] **Step 5:** Commit `feat(lora-server): serve node firmware and /update route`.

### Task 5: lora-server UIs — page and lora-tui

**Files:**
- Modify: `lora-server/src/page.html` (node card actions ~250, card state ~202, header), `lora-server/src/tui_view.rs` (`TuiCommand`, `parse_command`, `node_details`, tests), `lora-server/src/ui.rs` (key `u`, confirm prompt), `lora-server/src/app.rs` (confirm state)

**Interfaces:**
- Consumes: `/status.json` fields and `POST /update` (Task 4).
- Produces: `TuiCommand::Update { target: Option<u16>, force: bool }` (`None` = all); `App.confirm_update: Option<(Option<u16>, bool)>`.

- [ ] **Step 1: Write failing tests** in `tui_view.rs`:
  - `parse_update_commands`: `/update 10` → `Update { target: Some(10), force: false }`; `/update all force` → `Update { target: None, force: true }`; `/update`, `/update x`, `/update 10 now` → Err.
  - `update_command_form`: `Update{Some(10),true}` → `("/update", [("addr","10"),("force","1")])`; `Update{None,false}` → `("/update", [("addr","all")])`.
  - `node_details_shows_update`: node JSON with `"update": {"state":"downloading","detail":null,"target_version":"0.4.1+x","secs_ago":5}` → a line `update 5 s ago: downloading 0.4.1+x`; `failed`/`wifi` → `update … : failed (wifi)`, and `detail_tone` of that line is `Tone::Bad`; `rolled_back` → `Tone::Bad`; `updated` → `Tone::Good`.
- [ ] **Step 2:** `cargo test -p lora-server tui_view` → FAIL.
- [ ] **Step 3:** Implement the tui_view parts; in `ui.rs` key `u` on the selected node sets `confirm_update = Some((Some(a), false))`, prompt `Update node {a} over Wi-Fi? y/n` (all: `Update all nodes over Wi-Fi? y/n`), `y` runs the command; `/help` lists `/update <addr|all> [force]`. Page: header line "Published node firmware: X" (or "none"); per card "Update" button (confirm, sends `/update` with `force` from a checkbox on the card); an "Update all" button near the node list; card shows the update line with the same labels as lora-tui.
- [ ] **Step 4:** `cargo test -p lora-server` → PASS. Run lora-server locally without radio and view the page and lora-tui (tmux, 120×34) against it: update line and buttons render; clicking Update with no node gives the 400 message.
- [ ] **Step 5:** Commit `feat(lora-server): update controls on the page and in lora-tui`.

### Task 6: esp32-node protocol and pure OTA helpers (host-tested)

**Files:**
- Modify: `esp32-node/src/protocol.rs` (`Setting` ~87-130, encoders, tests)
- Create: `esp32-node/src/ota_meta.rs` (no ESP-IDF imports)

**Interfaces:**
- Produces:
  - `Setting::Update { force: bool }` (same wire as Task 1); `pub enum OtaProgress` identical to Task 1; `pub fn encode_ota_report(origin: u16, progress: &OtaProgress) -> String`.
  - `ota_meta.rs`: `pub struct VersionLine { pub version: String, pub size: u32, pub sha256: [u8; 32] }`; `pub fn parse_version_line(s: &str) -> Option<VersionLine>` (trims trailing `\n`; size ≤ 2031616 else None); `pub fn is_newer(candidate: &str, running: &str) -> Option<bool>` (None if either isn't SemVer); `pub const SLOT_SIZE: u32 = 0x1F0000`.

- [ ] **Step 1: Write failing tests:** copy Task 1's `update_setting_roundtrip`; `encode_ota_report` for all four states equals the Task 1 strings; in `ota_meta.rs`: `parse_version_line` valid/invalid (as Task 4 plus `size 2031617` → None); `is_newer`: `("0.4.0+a","0.3.0+b")` → Some(true); `("0.4.0+a","0.4.0+b.dirty")` → Some(false); `("0.4.0","0.4.0-rc.1")` → Some(true); `("0.4.0-rc.1","0.4.0")` → Some(false); `("0.4.0-rc.2","0.4.0-rc.10")` → Some(false) (numeric identifiers compare numerically); `("0.10.0","0.9.9")` → Some(true); `("1.0.0-alpha","1.0.0-alpha.1")` → Some(false); `("x","0.1.0")` → None.
- [ ] **Step 2:** Host run: copy `protocol.rs` (without `receive_raw`, as in the 2026-12-03 plan) and `ota_meta.rs` to `$CLAUDE_JOB_DIR/tmp/`, `rustc --edition 2021 --test <file> -o <bin> && <bin>` → FAIL (missing items).
- [ ] **Step 3:** Implement (SemVer 2.0.0 §11 precedence; hex decode by hand, no new crates).
- [ ] **Step 4:** Host run → PASS.
- [ ] **Step 5:** Commit `feat(esp32-node): update setting, OTA report and version helpers`.

### Task 7: esp32-node device side — partitions, build settings, updater, wiring

Not buildable here; the user's build is the test. Keep changes minimal and mirror existing code (`wifi_config.rs` for Wi-Fi, `Setting::Reboot` dispatch for the command).

**Files:**
- Create: `esp32-node/partitions.csv`, `esp32-node/src/ota.rs`, `esp32-node/ota.env.example`
- Modify: `esp32-node/sdkconfig.defaults`, `esp32-node/build.rs`, `esp32-node/Cargo.toml` (mdns component), `esp32-node/src/main.rs` (mod, Updater setup after `Peripherals::take()` ~287, dispatch ~742, main-loop drain, mark-valid), `.gitignore` (`esp32-node/ota.env`)

**Interfaces:**
- Consumes: Task 6.
- Produces (in `ota.rs`): `pub enum OtaEvent { Progress(OtaProgress), ReadyToRestart }`; `pub struct Updater`; `pub fn Updater::new(modem: Modem, sysloop: EspSystemEventLoop, nvs: EspDefaultNvsPartition) -> Updater`; `pub fn Updater::enabled() -> bool` (SSID compiled in); `pub fn Updater::start(&self, force: bool, events: mpsc::Sender<OtaEvent>) -> bool` (false = already running); `pub fn mark_running_valid()`.

- [ ] **Step 1:** `partitions.csv` exactly as Global Constraints; `sdkconfig.defaults` adds `CONFIG_PARTITION_TABLE_CUSTOM=y`, `CONFIG_PARTITION_TABLE_CUSTOM_FILENAME="partitions.csv"`, `CONFIG_ESPTOOLPY_FLASHSIZE_4MB=y`, `CONFIG_BOOTLOADER_APP_ROLLBACK_ENABLE=y`, with a comment pointing at the spec.
- [ ] **Step 2:** `build.rs`: read `ota.env` (KEY=VALUE lines, `#` comments) if present, else the environment; emit `cargo:rustc-env=` for the five keys (empty if unset, `OTA_BASE_URL` default per Global Constraints); `rerun-if-changed=ota.env` and `rerun-if-env-changed` for each key. `ota.env.example` lists the keys with placeholder values; `.gitignore` gets `esp32-node/ota.env`.
- [ ] **Step 3:** `Cargo.toml`: add ESP-IDF's mdns as a remote component (`[[package.metadata.esp-idf-sys.extra_components]] remote_component = { name = "espressif/mdns", version = "1.2" }`) so lwIP resolves `.local` names; initialise mDNS after Wi-Fi connects in `ota.rs`.
- [ ] **Step 4:** `ota.rs` worker thread per the spec's steps 2–6 (`BlockingWifi` station, network 1 then 2; `EspHttpConnection` GETs; `ota_meta::parse_version_line` / `is_newer`; `EspOta::initiate_update` → `write` per chunk while hashing with `esp_idf_svc::sys` mbedTLS SHA-256 → `complete`; size or hash mismatch → `abort`, `Failed("verify")`); a 3 min deadline checked between steps and chunks → `Failed("timeout")`; Wi-Fi stopped on every exit path; on success sends `ReadyToRestart`. Under the `wifi-config-portal` feature (modem already taken) `Updater::enabled()` is false.
- [ ] **Step 5:** `main.rs`: create the `Updater` (when not built with `wifi-config-portal`); `Setting::Update { force }` arm: always ack first (`encode_ack` + `radio.send`, like Reboot); then `!enabled` → report `Failed("disabled")`; queue non-empty or `settings_mode.is_some()` → `Failed("busy")`; else `updater.start(force, tx.clone())` (false → nothing more). Main loop drains the receiver each pass: `Progress(p)` → `radio.send(current.dest, encode_ota_report(..))` + `persistent_log::append`; `ReadyToRestart` → log + `esp_idf_hal::reset::restart()`. Call `ota::mark_running_valid()` once the radio is configured and the main loop is entered.
- [ ] **Step 6:** Rerun Task 6's host tests (protocol.rs changed) → PASS. Read the diff once against the spec's node section.
- [ ] **Step 7:** Commit `feat(esp32-node): Wi-Fi OTA updates with rollback`.

### Task 8: deploy.py `esp32-node` target

**Files:**
- Modify: `scripts/deploy.py` (choices, `main`, new functions), `scripts/test_deploy.py`

**Interfaces:**
- Produces: `def firmware_version_line(version: str, image: bytes) -> str`; `def check_ota_env(text: str | None) -> list[str]` (errors); `def publish_firmware_commands(remote_dir: str) -> list[str]` (the remote shell steps, for testing order); `FIRMWARE_SLOT_SIZE = 0x1F0000`.

- [ ] **Step 1: Write failing tests:** `test_firmware_version_line` (`b"abc"` → `"<version> 3 ba7816bf…15ad\n"`); `test_check_ota_env` (None → error mentioning `esp32-node/ota.env`; no SSID → error; SSID set → []); `test_image_larger_than_slot_refused` (main with a fake build step returning `FIRMWARE_SLOT_SIZE + 1` bytes → DeployError, nothing copied); `test_publish_writes_bin_before_version_via_rename` (commands: tmp bin → `mv` to `esp32-node.bin`, then tmp version → `mv` to `esp32-node.version`, in that order); `test_esp32_node_is_a_valid_target` (`main(["esp32-node","h","--dry-run"])` parses).
- [ ] **Step 2:** `uv run --with pytest pytest scripts/test_deploy.py` → new tests FAIL.
- [ ] **Step 3:** Implement: `esp32-node` added to the CLI choices (not to `COMPOSE_FILES`); its branch in `main`: check `ota.env`, `cargo build --release` in `esp32-node/`, `espflash save-image --chip esp32s3 target/xtensa-esp32s3-espidf/release/esp32-node <tmp>/esp32-node.bin`, size check, version = `VERSION` file + `git describe --always --dirty=.dirty --abbrev=8`, skip if the host's `esp32-node.version` equals the new line, else copy and run the publish commands with sudo into `/var/lib/lora-server/firmware` (`install -d` first). `--dry-run` stops before building. `--set` is rejected for this target.
- [ ] **Step 4:** `uv run --with pytest pytest scripts/test_deploy.py` → all PASS.
- [ ] **Step 5:** Commit `feat(deploy): publish esp32-node firmware for OTA`.

### Task 9: Docs and version

**Files:**
- Modify: `docs/protocols/lora_online_control_protocol.md`, `VERSION`
- Create: `docs/devices/esp32-s3/ota-updates.md`

- [ ] **Step 1:** Protocol doc: `update=` setting (apply-immediately, ack then background), `OTA` frame table (states, reasons), success via boot `VERSION`, rollback, the two firmware routes and `/update`, the new `/status.json` fields, `LORA_FIRMWARE_DIR`; note no deploy order needed (old nodes don't ack, old lora-server ignores `OTA`).
- [ ] **Step 2:** `ota-updates.md`: `ota.env` keys and the two-network router-change procedure; first flash over USB with the new layout: `espflash flash --bootloader target/xtensa-esp32s3-espidf/release/bootloader.bin --partition-table partitions.csv target/xtensa-esp32s3-espidf/release/esp32-node` (settings in NVS 0x9000 should survive; expect defaults if not); publishing: `uv run scripts/deploy.py esp32-node lora-base-station`; triggering from lora-tui (`u`, `/update`) and the page; the live test list from the spec's Testing section.
- [ ] **Step 3:** Commit `docs: OTA updates protocol and how-to`.
- [ ] **Step 4:** `VERSION` → `0.4.0`; commit `chore: bump version to 0.4.0` with the reason (node OTA updates, new protocol setting/frame) in the body.
- [ ] **Step 5:** Full check: `cargo test` at the repo root (esp32-node is not a workspace member) and `uv run --with pytest pytest scripts/test_deploy.py` → all PASS.
