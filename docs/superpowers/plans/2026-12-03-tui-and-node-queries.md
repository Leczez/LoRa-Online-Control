# lora-tui Monitoring/Configuration and Node Query Commands — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** lora-tui shows and configures lora-server's state from attach (nodes, problems, settings), and four new radio commands — ask config, ask status, ping/route ping, reboot — work from lora-tui and the lora-server page.

**Architecture:** Problem rules move into a shared `monitor-rules` crate (dashboard and lora-tui both use it). New text frames (`CFGQUERY`/`CFG`, `STATQUERY`/`STAT`, `PING`/`PONG`) and `Setting::Reboot` go into both protocol copies; lora-server stores the answers per node and exposes them in `/status.json` plus four POST routes. lora-tui's `HttpRadio` hands the UI the whole `/status.json` snapshot; pure view-model functions turn it into the status line, node table and details pane.

**Tech Stack:** Rust 2021 workspace, ratatui/crossterm (lora-tui), tiny_http, serde_json, ureq; ESP-IDF std Rust (esp32-node, **user builds**).

**Spec:** `docs/superpowers/specs/2026-12-03-tui-and-node-queries-design.md`

## Global Constraints

- Additive only: existing `/status.json` fields, HTTP routes, lora-tui commands and wire frames keep their names and shapes. Nodes without the new firmware must simply not answer.
- New frames are text, target/path explicit in the payload. Exact wire forms:
  - `CFGQUERY <target>` → `CFG <origin> addr=<a> dest=<d> freq_hz=<f> sf=<n> bw_hz=<b> cr=<c> sync_word=<s> tx_power_dbm=<p> hb_interval=<secs>`
  - `STATQUERY <target>` → `STAT <origin> bat=<pct>/<mv>|- si=<0|1|-> queue=<n> uptime=<secs>`
  - `PING <seq> <path> <rssis>` / `PONG <seq> <path> <rssis>`; `path` = comma-separated addresses, originator first, 2–5 entries; `rssis` = comma-separated dBm (`?` for a hop whose radio gave no reading) or `-` when empty.
  - Reboot = `CMD <target> <commander> reboot=1`; a `VERSION` report from that node also counts as its ack.
- Ping acting rule: on `PING` act only if `me == path[i]`, `i > 0`, radio sender `== path[i-1]`; on `PONG` only if `me == path[i]`, `i < len-1`, sender `== path[i+1]`. Append own received RSSI, then forward to the next station or (target) answer `PONG` back to `path[len-2]`.
- Ping timeout: 4 s per hop of the full round trip (`4 s × 2 × hops`), then "no answer".
- lora-tui reads lora-server only; `monitor-rules` called with `roc = None` must skip roc-server/MeOS/competition rules and take roc reachability from lora-server's `roc_reachable`.
- No `cargo` inside `esp32-node/` (no toolchain); node protocol tests run on the host with `rustc --test` on a copy without `receive_raw` (as in the previous plan).
- Commit after each task, conventional commits with the session attribution lines.

## Review Focus

1. **A ping overheard by a station not on its path, or one received from the wrong neighbour** — must be ignored, never forwarded (no packet storms). → Task 2 test `ping_action_ignores_overheard_and_wrong_sender`.
2. **Reboot acknowledgement lost** — the node must not be rebooted a second time by a retry; its boot `VERSION` ends the pending command. → Task 4 test `version_report_completes_pending_reboot`.
3. **Node with old firmware** — asks get no answer; lora-server marks the ping "no answer" after its timeout and leaves config/status absent rather than stale-looking. → Task 4 test `ping_times_out_to_no_answer`.
4. **lora-server not answering lora-tui** — status line says so with the age of the last data, the last data stays on screen. → Task 7 test `status_line_reports_disconnected_with_age`.
5. **Garbled CFG/STAT reply (truncated packet)** — parse returns None, nothing stored, no panic. → Task 2 test `cfg_and_stat_reject_truncated`.

---

### Task 1: `monitor-rules` shared crate

**Files:**
- Create: `monitor-rules/Cargo.toml` (lib; deps serde), `monitor-rules/src/lib.rs` (`pub mod rules; pub mod status;`)
- Move: `dashboard/src/rules.rs` → `monitor-rules/src/rules.rs`, `dashboard/src/status.rs` → `monitor-rules/src/status.rs` (`git mv`)
- Modify: `Cargo.toml` (members += `monitor-rules`), `dashboard/Cargo.toml` (dep `monitor-rules = { path = "../monitor-rules" }`), `dashboard/src/main.rs` (use `monitor_rules::{rules, status}`), `dashboard/Dockerfile` and `roc-server/Dockerfile` (`COPY monitor-rules monitor-rules`), `scripts/deploy.py` `SYNC_PATHS` += `"monitor-rules"`.

**Interfaces:**
- Produces: `monitor_rules::rules::problems(lora: Result<&LoraStatus, &str>, roc: Option<Result<&RocStatus, &str>>, t: &Thresholds) -> Vec<Problem>`; `None` skips the roc-server-unreachable-from-dashboard rule, all MeOS rules and the competition-mismatch rule. Everything else unchanged (`Problem`, `Level`, `Thresholds`, `duration`).

- [ ] **Step 1:** `git mv` the two files, create the crate, update existing tests to pass `Some(...)` for roc.
- [ ] **Step 2: Failing test** `rules_without_roc_data_skips_roc_rules` in `monitor-rules/src/rules.rs`: lora with `roc_reachable: Some(true)` + `roc = None` → empty; lora `roc_reachable: Some(false)` + `None` → exactly one `"roc"` alarm; a silent node still alarms with `None`.
- [ ] **Step 3:** `cargo test -p monitor-rules` → new test FAILS (signature).
- [ ] **Step 4:** Change the signature; dashboard passes `Some(roc)`.
- [ ] **Step 5:** `cargo test -p monitor-rules -p dashboard` PASS; `uv run --with pytest pytest -q scripts/test_deploy.py` PASS.
- [ ] **Step 6:** Commit `refactor: move the problem rules into a shared monitor-rules crate`.

### Task 2: New frames and route-ping logic in lora-server's protocol

**Files:**
- Modify: `lora-server/src/protocol.rs` (`Setting`, `Frame` encode/parse, new pure fn, tests)

**Interfaces:**
- Produces:
  - `Setting::Reboot` — wire `reboot=1` (parse rejects any other value).
  - `Frame::ConfigQuery { target: u16 }`, `Frame::ConfigReport { origin: u16, fields: Vec<(String, String)> }` (ordered as on the wire; parse requires all nine keys listed in Global Constraints, in any order; returns None otherwise), `Frame::StatusQuery { target: u16 }`, `Frame::StatusReport { origin: u16, battery: Option<(u8, u16)>, si_present: Option<bool>, queue: u32, uptime_s: u64 }`, `Frame::Ping { seq: u16, path: Vec<u16>, rssis: Vec<Option<i16>> }`, `Frame::Pong { seq: u16, path: Vec<u16>, rssis: Vec<Option<i16>> }` (a hop whose radio reported no RSSI is `None`, `?` on the wire).
  - `pub const MAX_PING_PATH: usize = 5;` (parse rejects paths shorter than 2 or longer than 5, and duplicate consecutive entries).
  - `pub enum PingAction { Ignore, Forward { to: u16, frame: Frame }, Answer { to: u16, frame: Frame }, Done { seq: u16, path: Vec<u16>, rssis: Vec<Option<i16>> } }`
  - `pub fn ping_action(frame: &Frame, me: u16, sender: u16, rssi: Option<i16>) -> PingAction` — applies the acting rule and appends `rssi`; `Done` when a `PONG` reaches `path[0] == me` from `path[1]`.

- [ ] **Step 1: Failing tests:** `cfgquery_and_cfg_roundtrip` (encode/parse with the exact wire string from Global Constraints), `stat_roundtrip_with_and_without_battery` (`bat=-`, `si=-`), `cfg_and_stat_reject_truncated` (missing key, cut mid-field), `ping_pong_roundtrip` (`PING 7 1,10,12 -72` and empty rssis `-`), `ping_path_limits` (len 1, len 6, `1,1,2` → None), `reboot_setting_roundtrip` (`reboot=1` ok, `reboot=0` None), `ping_action_forwards_and_appends_rssi` (node 10 gets `PING 7 1,10,12 -` from 1 at −72 → Forward to 12 with rssis `[-72]`), `ping_action_target_answers` (12 gets `PING 7 1,10,12 -72` from 10 at −104 → Answer to 10, `PONG 7 1,10,12 -72,-104`), `pong_travels_back_and_completes` (10 gets that PONG from 12 at −101 → Forward to 1 with three rssis; 1 gets it from 10 at −70 → Done with four rssis), `ping_action_ignores_overheard_and_wrong_sender` (station 11 not on path → Ignore; 12 gets the PING from 1 instead of 10 → Ignore; PONG at 12 from 10 → Ignore).
- [ ] **Step 2:** `cargo test -p lora-server --lib protocol` → FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** `cargo test -p lora-server` PASS (existing `match setting` sites use `_ =>`; add `Reboot` where exhaustive).
- [ ] **Step 5:** Commit `feat(lora-server): config/status query, ping and reboot frames`.

### Task 3: Node firmware — answer queries, ping, reboot (user builds)

**Files:**
- Modify: `esp32-node/src/protocol.rs` (mirror Task 2's `Setting::Reboot`, the six frames' encode/parse that a node needs — parse `CFGQUERY`/`STATQUERY`/`PING`/`PONG`, encode `CFG`/`STAT`/`PING`/`PONG` — `MAX_PING_PATH`, `PingAction`, `ping_action`, and their tests copied from Task 2)
- Modify: `esp32-node/src/main.rs` (receive dispatch near the `parse_version_query` branch ~line 597; command dispatch for `Reboot`)

**Interfaces:**
- Consumes: Task 2 wire formats (byte-for-byte identical encode/parse).
- Node replies: `CFG` from the live `current` config + `tx_power_dbm` + current `heartbeat_interval`; `STAT` from the last battery reading (`battery_valid` as used for HB), `si_connected` (as in HB flags), `queue = punch_queue.len() + pending_punch.is_some() as usize`, `uptime = boot_instant.elapsed().as_secs()`; send each reply to `src_addr` with `radio.send`, `recover_radio` on error, same as the VERSION reply. `PingAction::Forward/Answer` → `radio.send(to, frame.encode())`. `Setting::Reboot` → ack via `encode_ack`, log, `persistent_log::append(.., "reboot by command")`, `esp_idf_hal::reset::restart()`.

- [ ] **Step 1:** Copy Task 2's tests into `esp32-node/src/protocol.rs`; run the host test copy (strip `receive_raw` into `$CLAUDE_JOB_DIR/tmp/nodeproto.rs`, `rustc --edition 2021 --test`) → FAIL to compile (missing items).
- [ ] **Step 2:** Mirror the protocol code; rerun the host copy → all PASS.
- [ ] **Step 3:** Add the `main.rs` handling as described. Do not run cargo.
- [ ] **Step 4:** Commit `feat(esp32-node): answer config/status queries and pings, reboot on command` noting it wasn't compiled here.

### Task 4: lora-server daemon — send queries, store answers, forward pings

**Files:**
- Modify: `lora-server/src/daemon_state.rs` (per-node results), `lora-server/src/backend.rs` (command chain ~line 690, incoming frame match ~line 1015, VERSION handling ~line 1100, pending-command retain), `lora-server/src/web.rs` (`NodeView` additions)

**Interfaces:**
- Consumes: Task 2 frames, `ping_action`.
- Produces:
  - `NodeStatus` additions: `config: Option<(SystemTime, Vec<(String, String)>)>`, `status: Option<(SystemTime, u32 /*queue*/, u64 /*uptime_s*/)>`, `pings: Vec<PingResult>` (latest per distinct path, at most 8), `reboot: Option<(SystemTime, RebootState)>`.
  - `pub struct PingResult { path: Vec<u16>, seq: u16, sent: SystemTime, outcome: PingOutcome }`, `pub enum PingOutcome { Pending, Answered { rssis: Vec<Option<i16>>, rtt_ms: u64 }, NoAnswer }`, `pub enum RebootState { Requested, Acked, Rebooted }`.
  - `DaemonState::{record_config, record_status, ping_sent(target: u16, path, seq), ping_done(seq, rssis), expire_pings(now)}`; `record_status` also updates battery/SI like a heartbeat and `last_heard`.
  - Daemon commands: `CFGQUERY <addr>`, `STATQUERY <addr>`, `PING <hops>` (e.g. `12` or `10,12`; the daemon prepends its own address), `REBOOT <addr>` (sends `Setting::Reboot` through `pending_commands`; marks `Requested`; CMDOK → `Acked`; a `VersionReport` from that addr while a Reboot is pending removes it from `pending_commands` and marks `Rebooted`).
  - Incoming: `ConfigReport`/`StatusReport` → record; `Ping`/`Pong` → `ping_action(frame, own_addr, pkt.src_addr, pkt.rssi)`; Forward/Answer → `radio.send`; Done → `ping_done`. `expire_pings` runs each loop pass.
  - `/status.json` `nodes[]` additions: `config: {secs_ago, fields: {k: v}} | null`, `status: {secs_ago, queue, uptime_s} | null`, `pings: [{path, state: "pending"|"answered"|"no_answer", rssis, rtt_ms, secs_ago}]`, `reboot: {state, secs_ago} | null`.

- [ ] **Step 1: Failing tests:** daemon_state: `record_config_and_status_update_node` (status also sets battery and last_heard), `ping_sent_then_done_records_rtt_and_rssis`, `ping_times_out_to_no_answer` (expire with a time > 4 s × 2 × hops), `pings_keep_latest_per_path`; backend (FakeRadio harness like `test_nodetestpunch_sends_command_frame`): `cfgquery_command_sends_frame`, `ping_command_sends_ping_to_first_hop` (`PING 10,12` from own 2 → `TX` to 10 with `PING 1 2,10,12 -`), `incoming_ping_for_me_as_relay_is_forwarded` (FakeRadio `to_receive` a PING from 1 for path `1,2,12` → a send to 12), `version_report_completes_pending_reboot` (REBOOT 10, then a received `VERSION 10 x` → no further `reboot=1` sends after the retry interval and state `Rebooted`).
- [ ] **Step 2:** `cargo test -p lora-server --lib` → FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** `cargo test -p lora-server` PASS; real-server status test asserts the new keys appear (`"config": null`, `"pings": []`).
- [ ] **Step 5:** Commit `feat(lora-server): ask nodes for config and status, ping along a path, reboot`.

### Task 5: lora-server HTTP routes and page buttons

**Files:**
- Modify: `lora-server/src/web.rs` (routes + pure form helpers), `lora-server/src/page.html` (node card buttons/results)

**Interfaces:**
- Produces: `POST /askconfig` (`addr`), `POST /askstatus` (`addr`), `POST /ping` (`path`: `12` or `10,12`, whitespace allowed, URL-decoded), `POST /reboot` (`addr`) → `200 "ok"` or `400` with the reason. Pure `fn ping_command(form) -> Result<String, String>` (validates 1–4 hops, numbers, no own-address checks needed), `fn addr_command(form, verb: &str) -> Result<String, String>`.

- [ ] **Step 1: Failing tests:** `ping_command_accepts_direct_and_via` (`path=12` → `PING 12`; `path=10%2C+12` → `PING 10,12`), `ping_command_rejects_too_many_hops_and_garbage`, `addr_command_builds_and_rejects`, and a real-server test posting `/askconfig` and `/reboot` that reads the commands from the channel.
- [ ] **Step 2:** Run → FAIL. **Step 3:** Implement routes.
- [ ] **Step 4:** Page: each node card gets Ask config, Ask status, Ping (with a "via" input, e.g. `10` or `10,11`), Reboot (`confirm("Reboot node N? It drops out for about 30 s.")`); shows config (one line: `433.92 MHz SF11 BW125 CR4/5 sync 0x12 10 dBm hb 60 s`), status (`queue 0, up 3 h 12 min`), ping results (`1→10→12: −72, −104 / −101, −70 dBm, 6.1 s` or `no answer`), reboot state. Screenshot at 390 px with a fixture.
- [ ] **Step 5:** `cargo test -p lora-server` PASS. Commit `feat(lora-server): config, status, ping and reboot on the status page`.

### Task 6: lora-tui snapshot plumbing

**Files:**
- Modify: `lora-server/src/backend.rs` (`Radio` trait, `HttpRadio`), `lora-server/src/app.rs` (`App` holds the snapshot)

**Interfaces:**
- Produces:
  - `Radio::snapshot(&self) -> Option<(serde_json::Value, Instant)>` — default `None`; `HttpRadio` returns the latest parsed `/status.json` and when it was fetched (kept on fetch failure).
  - `Radio::post_form(&self, route: &str, form: &[(&str, &str)]) -> anyhow::Result<String>` — default `Err("needs lora-tui attached to lora-server")`; `HttpRadio` posts and returns the body or an error with the server's message.
  - On attach, `HttpRadio`'s first poll delivers the existing log history as events too (the `seq` cursor starts at 0 rather than at the current max) so the Traffic view isn't empty.
  - `App.snapshot: Option<(serde_json::Value, Instant)>`, refreshed each tick from `radio.snapshot()`.

- [ ] **Step 1: Failing tests** (backend, real `web::spawn_server` like `test_http_radio_*`): `http_radio_snapshot_has_nodes` (state with a node → `snapshot()` contains it), `http_radio_replays_existing_log_on_attach` (log lines pushed before attach arrive as events), `http_radio_post_form_returns_server_error_text` (POST `/settestcard` `x` → Err containing "not a card number").
- [ ] **Step 2:** Run → FAIL. **Step 3:** Implement. **Step 4:** PASS.
- [ ] **Step 5:** Commit `feat(lora-tui): receive lora-server's full status, replay history on attach`.

### Task 7: lora-tui view model and command parser (pure)

**Files:**
- Create: `lora-server/src/tui_view.rs` (+ `pub mod tui_view;` in `lib.rs`)
- Modify: `lora-server/Cargo.toml` (dep `monitor-rules = { path = "../monitor-rules" }`)

**Interfaces:**
- Produces:
  - `pub struct StatusLine { pub summary: String, pub problems: Vec<(monitor_rules::rules::Level, String)>, pub disconnected: Option<u64> }`, `pub fn status_line(snap: Option<&(serde_json::Value, Instant)>, now: Instant) -> StatusLine` — summary e.g. `"lora-server 1  radio ✓  roc-server ✓  competition 10  waiting 0"`; problems from `monitor_rules::rules::problems(lora, None, &Thresholds::default())`; `disconnected = Some(secs)` when the snapshot is older than 3 s.
  - `pub struct NodeRow { pub addr: u16, pub level: Option<Level>, pub cells: [String; 8] }` (Node, Heard, Signal, Batt, SI, Punches, Version, Test punch), `pub fn node_rows(snap: &serde_json::Value) -> Vec<NodeRow>` — expected ∪ heard, worst first then by addr, like the monitor.
  - `pub fn node_details(snap: &serde_json::Value, addr: u16) -> Vec<String>` — config line, status line, ping lines, reboot state (formats as in Task 5).
  - `pub enum TuiCommand { Expected(String), TestCard(String), NodeTestPunch { addr: u16, station: Option<u8> }, TestPunch { card: u32, station: u8, time_s: u32 }, AskConfig(u16), AskStatus(u16), Ping { target: u16, via: Vec<u16> }, Reboot(u16) }`, `pub fn parse_command(line: &str) -> Option<Result<TuiCommand, String>>` (None = not one of these, fall through to the existing dispatch). `/testpunch` accepts `time_s` or `HH:MM[:SS]` (reuse `web::parse_hms` — make it `pub(crate)`). `TuiCommand::route_and_form(&self) -> (&'static str, Vec<(&'static str, String)>)` maps to the HTTP routes.

- [ ] **Step 1: Failing tests:** `status_line_ok_and_problems` (fixture JSON with a silent node → one alarm), `status_line_reports_disconnected_with_age`, `node_rows_worst_first_include_expected`, `node_details_formats_config_status_pings`, `parse_command_all_forms` (each command incl. `/ping 12 via 10,11`, `/testpunch 1 31 14:32:05`, `/expected` with empty value), `parse_command_errors_name_the_problem` (`/ping x`, `/reboot`, `/ping 1 via 1,2,3,4,5`), `parse_command_unknown_falls_through` (`/dest 5` → None).
- [ ] **Step 2:** Run → FAIL. **Step 3:** Implement. **Step 4:** `cargo test -p lora-server` PASS.
- [ ] **Step 5:** Commit `feat(lora-tui): view model and commands for monitoring and configuration`.

### Task 8: lora-tui rendering, views and keys

**Files:**
- Modify: `lora-server/src/ui.rs` (render functions, key handling, `/help` text), `lora-server/src/app.rs` (view state: `view: View { Nodes, Traffic }`, `selected: Option<u16>`, `confirm: Option<Confirm>`)

**Interfaces:**
- Consumes: Task 6 snapshot/post_form, Task 7 view model and parser.
- Behaviour: layout per the spec's sketch (status block 2 lines, tab bar, Nodes table + details pane or Traffic log, Send line). Tab / `1` / `2` switch views (only when the input line is empty, so typing isn't hijacked); in Nodes with empty input: ↑/↓ select, `c` ask config, `s` ask status, `p` ping, `t` node test punch, `r` reboot → confirm prompt `Reboot node N? y/n` in the Send line. Commands from Task 7 go through `radio.post_form`; the result or error is logged in Traffic and flashed in the Send line title. Direct-radio mode (no snapshot): keep today's panels and show "status view needs lora-tui attached to lora-server" in the status block. `q`/Esc quit only when the input is empty.

- [ ] **Step 1:** Implement; keep `ui.rs` command dispatch: first `tui_view::parse_command`, else the existing chain.
- [ ] **Step 2: Verify:** build; run lora-server locally (no radio, as before) with a node injected via the existing test harness is not possible here — instead run lora-tui in tmux against (a) a local lora-server and (b) the base station at 80×24 and 120×34; capture with `tmux capture-pane -p`; check status line, table, details, Tab switching, `/expected 10` and `/testcard 511764` taking effect (visible in the next snapshot), reboot confirm prompt (answer `n`).
- [ ] **Step 3:** `cargo test --workspace` PASS. Commit `feat(lora-tui): nodes and traffic views, status line, node keys`.

### Task 9: Docs, deploy, live check

**Files:** `docs/protocols/lora_online_control_protocol.md`

- [ ] **Step 1:** Document the new frames (wire table, ping acting rule, hop limit, `?` RSSI, reboot ack by `VERSION`), the four routes and the new `/status.json` node fields. Commit `docs: node queries, route ping and reboot`.
- [ ] **Step 2:** Ask the user to deploy (`uv run scripts/deploy.py all lora-base-station`, needs their sudo password) and to build/flash the node firmware.
- [ ] **Step 3:** Live check after both: ask config / ask status / ping node 10 from lora-tui and the page; route ping via a second station when one exists; reboot node 10 with confirmation and see `rebooted`.
