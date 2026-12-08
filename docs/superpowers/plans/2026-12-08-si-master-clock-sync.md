# SI Master Clock (set by command, warn when out of sync) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Nodes keep a beacon-synced clock, set their SI master's clock only when the operator sends `settime`, and warn the base when the master's clock is out of sync.

**Architecture:** lora-server's beacon becomes a 6-byte binary frame carrying its Unix time and UTC offset; nodes set their system clock from it. A new `siclock=1` command makes the node's SI thread write the master's clock (SI `0xF6`, verified with `0xF7`) and report `SICLOCK …`; the node measures the master's offset on connect, after `settime` and from punches, and reports it in heartbeats (field type 3), which feeds a shared warning rule.

**Tech Stack:** Rust (lora-server, monitor-rules, dashboard; esp32-node ESP-IDF), host tests via `rustc --test` harness `$CLAUDE_JOB_DIR/tmp/nodetest.sh`.

**Spec:** `docs/superpowers/specs/2026-12-08-si-master-clock-sync-design.md`

## Global Constraints

- Beacon: `[0x04][unix_s: u32 BE][utc_offset: i8, 15-minute units]`; replaces the text `BEACON <origin>` (unreleased). Log line `TX 65535 BEACON 2026-12-08 21:04:05 +01:00`.
- Node sets its clock to `unix_s` + beacon time on air (`Config::tx_airtime_us(len)`).
- Command `CMD <n> <me> siclock=1` (`Setting::SetSiClock`, apply-immediately). Result `SICLOCK <origin> ok <offset_s>` | `SICLOCK <origin> notsynced` | `nomaster` | `failed`.
- The node never sets the master without `siclock=1`; refuses (`notsynced`) without a synced clock.
- SI: `0xF7` GET TIME (no data; reply = 2-byte station code + 7 time bytes), `0xF6` SET TIME (7 bytes: year % 100, month, day, `(dow << 1) | pm` with 0 = Sunday, seconds in the 12-h half BE ×2, 1/256 s). Vectors: 2000-01-01 00:00:00 → `00 01 01 0C 00 00 00`; 12:00:00 → `00 01 01 0D 00 00 00`; 11:59:59.250 → `00 01 01 0C A8 BF 40`.
- Heartbeat field type 3 = SI master clock offset, i16 seconds BE, clamped ±32767, only when known.
- Warning threshold: |offset| > 120 s; message `Node <n>: SI master clock off by <+3 h 12 min> — send Set SI clock`; OLED line `SI   clock +3h12m`.
- `/status.json` additive: node `si_clock_offset_s`, node `si_clock_set {state, offset_s, secs_ago}` (states `requested acked ok notsynced nomaster failed no_answer`), top-level `base_time {unix_s, utc_offset_s}`.
- `SETTIME all` goes one node at a time (like `UPDATE all`).
- Version stays 0.4.0. No attribution trailers in commits.

## Review Focus

1. A node that hasn't heard a beacon since boot must never write the master and must not report an offset (no warning from an unsynced clock) — Task 5 (`settime_refused_when_unsynced` path) and Task 3 (`offset_unknown_without_sync`).
2. Offsets across midnight and the 12-hour AM/PM wrap (punch at 23:59:58 vs node 00:00:03 = −5 s, not +86395) — Task 3 tests.
3. A master that never answers GET/SET TIME (old firmware, basic protocol) → `failed`, punch reading unaffected — Task 4 test with a silent transport.
4. DST: offset +7200 vs +3600 shifts local time by an hour — Task 3 test.
5. Old nodes receiving the binary beacon ignore it; old lora-servers skip heartbeat field 3 by its length — Task 1 test (unknown field skipped is already covered; add a beacon-ignored-by-text-parser test).

---

### Task 1: lora-server wire format

**Files:** Modify `lora-server/src/protocol.rs`, `lora-server/src/backend.rs` (beacon send/log, `describe_payload`, heartbeat field 3 parse, received beacon ignored)

**Interfaces — Produces:**
- `pub const TAG_BEACON: u8 = 0x04`; `pub fn encode_beacon(unix_s: u32, utc_offset_quarters: i8) -> Vec<u8>`; `pub fn parse_beacon(bytes: &[u8]) -> Option<(u32, i8)>`.
- `Setting::SetSiClock` (`siclock=1`).
- `pub enum SiClockResult { Ok(i32), NotSynced, NoMaster, Failed }`; `Frame::SiClockReport { origin: u16, result: SiClockResult }`.
- `Heartbeat.si_clock_offset_s: Option<i16>`.
- `Frame::Beacon` (text) removed.

- [ ] Tests: `beacon_binary_roundtrip` (`encode_beacon(1_765_219_445, 4)` = `[0x04, 0x69, 0x37, 0x2B, 0x75, 0x04]`… compute the 4 bytes from the value; parse back; wrong tag/length → None); `beacon_described_with_local_time` (`describe_payload` of that frame contains `BEACON` and `+01:00`); `binary_beacon_is_not_a_text_frame` (`Frame::parse` of its bytes as lossy text → None); `siclock_setting_roundtrip`; `siclock_reports_roundtrip` (all four forms; `SICLOCK 10 ok x`, `SICLOCK 10 dancing` → None); `heartbeat_field3_si_offset` (field `0x32 0xFF 0x38` → Some(-200)); beacon test in backend: `beacon_sent_every_interval` now matches a log line starting `TX 65535 BEACON `.
- [ ] Run `cargo test -p lora-server` → new tests FAIL; implement (beacon from `chrono::Local::now()`: unix, offset/900); run → PASS; commit `feat(lora-server): binary beacon with time, siclock command and report, SI offset in heartbeats`.

### Task 2: lora-server state, command, UIs; rule; competition monitor

**Files:** Modify `lora-server/src/daemon_state.rs`, `backend.rs` (`SETTIME`), `web.rs` (`POST /settime`, status fields), `tui_view.rs`, `ui.rs` (key `k`), `page.html`; `monitor-rules/src/{status,rules}.rs`; `dashboard/src/main.rs` (`POST /api/settime`), `dashboard/assets/index.html`.

**Interfaces — Consumes:** Task 1. **Produces:** `enum SiClockState` (+`as_str`), `NodeStatus.si_clock_offset_s: Option<i16>`, `NodeStatus.si_clock_set: Option<SiClockSet>`, `DaemonState::{set_si_clock, si_clock_acked, si_clock_no_answer, record_si_clock_report, record_si_clock_offset}`; `TuiCommand::SetTime(Option<u16>)`; `monitor_rules::rules::offset_text(i64) -> String`; `Thresholds.si_clock_warn_s = 120`.

- [ ] Tests: daemon_state `si_clock_states` (requested→acked→ok with offset; late ack doesn't regress; no_answer only from requested; heartbeat without field 3 clears the offset); backend `settime_command_sends_and_tracks` (`SETTIME 10` → `TX 1 CMD 10 2 siclock=1`, `SICLOCK 10 ok 0` → state ok), `settime_all_one_at_a_time`; web `settime_route` (`addr=10` → `SETTIME 10`, `addr=all` → `SETTIME all`, bad → 400, no nodes → 400) and status shows `si_clock_offset_s`, `si_clock_set`, `base_time`; monitor-rules `rules_si_clock_offset` (121 → Warn `Node 10: SI master clock off by +2 min — send Set SI clock`; 120 → none; −11520 → `-3 h 12 min`), `offset_text` cases (`45`→`+45 s`, `-3600`→`-1 h`, `11520`→`+3 h 12 min`); tui `parse_settime` (`/settime 10`, `/settime all`, bad), details line `SI clock: off by +3 h 12 min`; dashboard `settime_is_forwarded`.
- [ ] Run tests → FAIL; implement (page: node card button "Set SI clock" + "Set SI clock on all nodes"; competition monitor: same, forwarded to lora-server `/settime`); run `cargo test` → PASS; render check of the page; commit `feat: Set SI clock command and SI clock warning in all UIs`.

### Task 3: node pure helpers

**Files:** Create `esp32-node/src/si_clock.rs` (no ESP-IDF); modify `esp32-node/src/protocol.rs`; extend the host harness.

**Interfaces — Produces:** `protocol::parse_beacon(bytes: &[u8]) -> Option<(u32, i8)>` (replaces the text one); `Setting::SetSiClock`; `protocol::SiClockResult` (as Task 1) + `encode_si_clock_report(origin, &SiClockResult) -> String`; `encode_heartbeat(battery, si_present, chip_temp_c, battery_temp_c, si_clock_offset_s: Option<i16>)`; in `si_clock.rs`: `local_seconds_of_day(unix_s: i64, utc_offset_s: i32) -> u32`, `si_time_bytes(unix_ms: i64, utc_offset_s: i32) -> [u8; 7]`, `si_seconds_of_day(bytes: &[u8; 7]) -> u32`, `offset_s(master_s: u32, node_s: u32) -> i32` (shortest, mod 86400), `offset_12h_s(master_12h_s: u32, node_s: u32) -> i32` (mod 43200), `pub const WARN_OFFSET_S: i32 = 120`, `out_of_sync(i32) -> bool`, `clamp_i16(i32) -> i16`.

- [ ] Tests: the three SI vectors (unix of 2000-01-01T00:00:00Z with offset 0 → `00 01 01 0C 00 00 00`, etc.) and `si_seconds_of_day` back; `local_seconds_of_day` with +3600 and +7200 (DST); `offset_s(86398, 3) == 5`, `offset_s(3, 86398) == -5`; `offset_12h_s` across noon; `out_of_sync(120) == false`, `(121) == true`; binary beacon parse (and text `BEACON 1` → None); `siclock=1` parse; `encode_si_clock_report` four forms equal Task 1's wire; heartbeat with field 3 bytes equal what Task 1's parser reads as Some(-200).
- [ ] Run harness → FAIL; implement (civil date from days: Howard Hinnant's `civil_from_days`); harness → PASS; commit `feat(esp32-node): clock and SI time helpers, siclock command, beacon with time`.

### Task 4: node SiReader GET/SET TIME

**Files:** Modify `esp32-node/src/sportident.rs` (+ its host test copy in the harness if it isn't host-compilable — then test the framing/reply parse as pure functions `build_get_time() -> Vec<u8>`, `build_set_time(&[u8;7]) -> Vec<u8>`, `parse_time_reply(&[u8]) -> Option<[u8; 7]>`).

**Interfaces — Produces:** `SiReader::get_time(&mut self) -> anyhow::Result<[u8; 7]>`, `SiReader::set_time(&mut self, t: &[u8; 7]) -> anyhow::Result<()>` (timeout 1 s each, punches that arrive meanwhile are buffered, not lost).

- [ ] Tests: `build_get_time` = `FF 02 F7 00 <crc> 03`; `build_set_time` with the 00:00:00 vector, CRC matching `crc16`; `parse_time_reply` skips the 2-byte station code; a reply with wrong command or short data → None; silent transport → `get_time` Err within the timeout (if testable on host; else on device).
- [ ] Harness → FAIL; implement; → PASS; build both boards; commit `feat(esp32-node): SI master get/set time`.

### Task 5: node wiring

**Files:** Create `esp32-node/src/clock.rs` (device statics); modify `main.rs`, `sportident.rs` (`now_seconds_of_day` from `clock`), `node_status.rs` (`StatusView.si_clock_offset_s: Option<i32>`, OLED line), `board/*` only if needed.

**Interfaces — Consumes:** Tasks 3–4. **Produces:** `clock::set_from_beacon(unix_s: u32, offset_quarters: i8, airtime_us: u64)`, `clock::now_unix_ms() -> Option<i64>` (None until synced), `clock::utc_offset_s() -> i32`.

- [ ] Test (host, node_status): `oled_si_clock_line` (`Some(11520)` → line 3 `SI   clock +3h12m`; `Some(30)` → `SI   connected`).
- [ ] Implement: beacon → `clock::set_from_beacon` + `BaseLink::heard`; SI thread gets an `mpsc::Receiver<()>` for settime requests and an `Arc<AtomicI32>` offset (`i32::MIN` = unknown) — on connect and after each settime: `get_time` → offset (only when synced); per autosend punch: `offset_12h_s`; settime: unsynced → `NotSynced`, no master → `NoMaster`, else `set_time(si_time_bytes(now, offset))` + `get_time` verify → `Ok(offset)`/`Failed`; results go to the main loop over a channel and out as `SICLOCK` frames; `Setting::SetSiClock` arm acks then requests; heartbeat includes `clamp_i16(offset)` when known; OLED gets the offset.
- [ ] Harness → PASS; builds `board-proto` (+ debug-console, wifi-config-portal) and `board-pcb-v1` → no warnings; commit `feat(esp32-node): beacon-synced clock, settime for the SI master, clock warning`.

### Task 6: docs

- [ ] Protocol doc (binary beacon, `siclock=1`, `SICLOCK`, heartbeat field 3, SI commands), `docs/devices/esp32-s3/si-master-clock.md` (what the node does, how to test on the bench with SI Config+), update pcb-v1.md OLED lines; full check (`cargo test`, deploy tests, node harness, both builds) → green; commit `docs: SI master clock`.
