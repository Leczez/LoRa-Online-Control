# Monitoring Dashboard, Service Page Polish, Node Test Punch — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A separate race-monitoring dashboard (one phone-first page over both services), polished configuration pages on lora-server and roc-server, an expected-nodes list, and a remote "send a test punch from node N" command.

**Architecture:** lora-server and roc-server grow richer `/status.json` (additive only). A new workspace crate `dashboard` (tiny_http) fetches both server-side, computes the problem list with a pure, unit-tested rules function, and serves one static HTML/JS page that polls `/api/status`. The node test punch is a new `Setting::TestPunch` on the existing CMD/ACK retry path; the node queues it as a synthetic card readout so it travels the real PUNCH/PACK path.

**Tech Stack:** Rust 2021 workspace, tiny_http 0.12, serde/serde_json, ureq 2, rusqlite, chrono (lora-server); plain HTML/CSS/JS (no build step); podman-compose; Python 3 (`scripts/deploy.py`, run via uv); ESP-IDF std Rust (esp32-node, **built and flashed by the user only**).

**Spec:** `docs/superpowers/specs/2026-12-03-monitoring-dashboard-design.md`

## Global Constraints

- Additive API changes only: every existing route and every existing `/status.json` field of lora-server (`/status.json`, `/send`, `/sendbin`, `/setdest`, `/cmd`, `/setcfg`, `/queryversion`, `/testpunch`, `/setcompetitionid`, `/clearpunch*`) and roc-server (`/roc`, `/mip`, `/punches`, `/health`, `/status.json`) keeps its name, method, and shape. lora-tui and MeOS depend on them.
- No authentication, no HTTPS (LAN/VPN only, as today).
- No JavaScript build toolchain; static assets embedded with `include_str!`.
- Phone first: usable at 360–430 px wide with no horizontal page scroll.
- Nothing may assume lora-server, roc-server and the dashboard share a host — all cross-service access is by configured URL.
- `esp32-node` cannot be compiled or tested in this environment (no xtensa toolchain). Firmware edits mirror existing patterns exactly; the user builds/flashes. Do not run `cargo` inside `esp32-node/`.
- Status thresholds (defaults, all env-overridable in the dashboard): node silent orange > 150 s, red > 300 s; never-heard expected node red after 300 s from lora-server start; push backlog orange > 15 s, red > 60 s; MeOS poll orange > 45 s, red > 120 s or never; MeOS rejected poll red if within last 120 s; unfetched by MeOS orange > 30 s, red > 90 s.
- Battery never drives the banner.
- Test punches use one configurable test card number; with none set, test-punch actions are refused (HTTP 400 "set a test card number first") and buttons disabled.
- Commit after each task with a conventional-commit message ending with the session's attribution lines.

## Review Focus

1. **lora-server down, roc-server up (or vice versa)** — the dashboard must show "lora-server not answering" and node cards as *unknown*, never as "silent" (no false node alarms from missing data). → Task 7 test `rules_lora_down_marks_nodes_unknown_not_silent`.
2. **Command retries delivering the same test punch twice** — the node must queue exactly one punch per `(card, station, time)`. → Task 2 test `repeat_test_punch_is_detected`.
3. **roc-server just restarted, MeOS hasn't polled yet** — no "unfetched" alarm for old punches; only the "MeOS hasn't polled" rule applies. → Task 6 test `unfetched_is_none_before_first_poll`.
4. **Expected-nodes input typed loosely on a phone** ("10, 12,,12 x") — blanks and duplicates tolerated, any non-number rejected with a 400 naming it, nothing saved on error. → Task 4 test `parse_expected_nodes_tolerates_blanks_and_dupes_rejects_garbage`.
5. **Test punch requested with no test card set** — refused with a clear message, no command sent. → Task 5 test `node_test_punch_refused_without_test_card`.

---

### Task 1: `Setting::TestPunch` in lora-server's protocol

**Files:**
- Modify: `lora-server/src/protocol.rs` (enum `Setting` ~line 36, `encode`/`parse` ~56–90, tests)

**Interfaces:**
- Produces: `Setting::TestPunch { card_id: u32, station: u8, time_s: u32 }`, wire text `testpunch=<card_id>/<station>/<time_s>` (e.g. `testpunch=511764/31/43200`). Keeps `Copy`.

- [ ] **Step 1: Write failing tests** in `protocol.rs`'s test module:
  - `test_testpunch_roundtrip`: `Setting::TestPunch{card_id:511764,station:31,time_s:43200}.encode() == "testpunch=511764/31/43200"` and `Setting::parse` of that string returns the same value.
  - `test_testpunch_parse_rejects_bad`: `parse("testpunch=1/2")`, `parse("testpunch=1/300/5")` (station > u8), `parse("testpunch=a/2/3")`, `parse("testpunch=1/2/86400")` all `None` (time_s must be < 86400).
  - `test_command_frame_with_testpunch`: `Frame::parse("CMD 10 1 testpunch=511764/31/43200")` yields `Frame::Command{target:10,commander:1,setting:TestPunch{..}}`.
- [ ] **Step 2:** `cargo test -p lora-server protocol` → the three tests FAIL (no variant).
- [ ] **Step 3:** Add the variant with a doc comment (apply-immediately tier, can't strand a node), its `encode` arm, and a `parse` arm splitting `val` on `/` into exactly three fields.
- [ ] **Step 4:** `cargo test -p lora-server` → all PASS (lora-server's own command handler already has a `_ =>` arm, so it compiles unchanged and won't ack a test punch addressed to itself).
- [ ] **Step 5:** In `docs/protocols/lora_online_control_protocol.md`, "Command Packets": add `TestPunch` to the apply-immediately tier, its wire form, and that the node queues it as a one-punch card readout sent via the normal PUNCH path, ignoring an identical repeat.
- [ ] **Step 6:** Commit `feat(lora-server): add the TestPunch command setting`.

### Task 2: Node firmware — handle `testpunch` (user builds)

**Files:**
- Modify: `esp32-node/src/protocol.rs` (enum `Setting` ~line 72, `encode`/`parse`, tests)
- Modify: `esp32-node/src/main.rs` (command dispatch `match setting` ~line 615–700; state before the main `loop` ~line 578)

**Interfaces:**
- Consumes: wire format from Task 1 (must match byte-for-byte).
- Produces: `pub fn is_repeat_test_punch(last: Option<(u32, u8, u32)>, new: (u32, u8, u32)) -> bool` in `esp32-node/src/protocol.rs`.

- [ ] **Step 1:** Mirror Task 1's variant, `encode`, `parse` and its three tests (same values) in `esp32-node/src/protocol.rs`, plus test `repeat_test_punch_is_detected`: `is_repeat_test_punch(None,(1,2,3))==false`, `(Some((1,2,3)),(1,2,3))==true`, `(Some((1,2,3)),(1,2,4))==false`.
- [ ] **Step 2:** Implement `is_repeat_test_punch` (equality on `last`).
- [ ] **Step 3:** In `main.rs`, add `let mut last_test_punch: Option<(u32, u8, u32)> = None;` beside `pending_punch`, and an arm before `_ =>`: `Setting::TestPunch { card_id, station, time_s }` → if not a repeat, push `CardReadout { card_id, punches: vec![ControlPunch { station, time_s }] }` onto `punch_queue` (back) and log `"test punch queued: card {} station {} time {}"`; set `last_test_punch`; evaluate to `true` either way (so a repeat is re-acked).
- [ ] **Step 4:** Do **not** run cargo here. Re-read both files for exact-match wire text against `lora-server/src/protocol.rs`.
- [ ] **Step 5:** Commit `feat(esp32-node): send a test punch on command` and note in the message body that it was not compiled here.

### Task 3: lora-server status data — RSSI from heartbeats, last heard, uptime, push stats

**Files:**
- Modify: `lora-server/src/daemon_state.rs` (`NodeStatus`, `DaemonState`, `record_heartbeat`, tests)
- Modify: `lora-server/src/backend.rs:994` (heartbeat call site passes `pkt.rssi`)
- Modify: `lora-server/src/punch_buffer.rs` (schema migration, new stats query, tests)
- Modify: `lora-server/src/pusher.rs` (record outcomes)
- Modify: `lora-server/src/web.rs` (`NodeView`, `StatusView`, `build_status`)

**Interfaces:**
- Produces:
  - `DaemonState::record_heartbeat(&mut self, node: u16, battery: Option<(u8,u16)>, si_present: Option<bool>, rssi: Option<i16>)` — updates `last_rssi` when `Some`.
  - `NodeStatus::last_heard() -> Option<SystemTime>` = max(last_heartbeat, last_punch).
  - `DaemonState.started: SystemTime` (set in `new_shared`).
  - `PunchBuffer::unsent_stats(&self) -> Result<(usize, Option<i64>)>` = (count, oldest `created_at` unix seconds). New column `created_at INTEGER NOT NULL DEFAULT (strftime('%s','now'))`, added by migration when missing (same `pragma_table_info` pattern as `roc-server/src/store.rs:48`).
  - `pub struct PushStats { last_ok: Option<SystemTime>, last_error: Option<(SystemTime, String)> }`, `pub type SharedPushStats = Arc<Mutex<PushStats>>` in `pusher.rs`; `pusher::spawn(.., stats: SharedPushStats)`.
  - `/status.json` additions: `nodes[].last_heard_secs_ago`, `started_secs_ago`, `heartbeat_interval_secs` (from args), `push: { unsent, oldest_unsent_secs_ago, last_push_ok_secs_ago, last_push_error, last_push_error_secs_ago }`.

- [ ] **Step 1: Failing tests:** `test_record_heartbeat_updates_rssi` (Some(-72) stored; a later `None` keeps -72); `test_last_heard_is_newest_of_heartbeat_and_punch`; in `punch_buffer.rs`: `test_unsent_stats_counts_and_oldest` (two records → `(2, Some(t))` with `t` ≤ now; after `mark_sent` both → `(0, None)`) and `test_open_migrates_old_schema` (create the old table without `created_at`, insert a row, `open` → `unsent_stats` works).
- [ ] **Step 2:** `cargo test -p lora-server` → new tests FAIL / don't compile.
- [ ] **Step 3:** Implement the interfaces above; update every `record_heartbeat` caller (backend.rs:994 and tests) and `pusher::spawn`'s caller in `backend.rs::setup_punch_pipeline`; set `last_ok` on a successful post and `last_error` with the error text on failure.
- [ ] **Step 4:** `cargo test -p lora-server` → PASS; `cargo build -p lora-server` → OK.
- [ ] **Step 5:** Commit `feat(lora-server): expose RSSI from heartbeats, last-heard, and push state`.

### Task 4: lora-server settings — expected nodes and test card, persisted

**Files:**
- Modify: `lora-server/src/punch_buffer.rs` (settings table)
- Create: `lora-server/src/settings.rs` (parsing + shared state)
- Modify: `lora-server/src/lib.rs`, `lora-server/src/args.rs`, `lora-server/src/backend.rs` (load at startup), `lora-server/src/web.rs` (routes, status fields)

**Interfaces:**
- Produces:
  - `PunchBuffer::get_setting(&self, key: &str) -> Result<Option<String>>`, `PunchBuffer::set_setting(&self, key: &str, value: &str) -> Result<()>` (table `settings(key TEXT PRIMARY KEY, value TEXT NOT NULL)`). Keys: `expected_nodes`, `test_card_id`.
  - `settings::parse_expected_nodes(s: &str) -> Result<Vec<u16>, String>` — split on `,` and whitespace, ignore blanks, dedupe, sort; `Err("not a node address: x")` on the first invalid token.
  - `settings::parse_test_card(s: &str) -> Result<Option<u32>, String>` — empty → `Ok(None)`.
  - `pub struct OperatorSettings { pub expected_nodes: Vec<u16>, pub test_card_id: Option<u32> }`, `pub type SharedSettings = Arc<Mutex<OperatorSettings>>`.
  - Args: `LORA_EXPECTED_NODES` / `--expected-nodes` and `LORA_TEST_CARD_ID` / `--test-card-id`, used only when nothing is saved yet.
  - Routes: `POST /setexpectednodes` (form `expected_nodes`), `POST /settestcard` (form `test_card_id`) → save to DB then shared state; 400 with the parse error text, nothing saved.
  - `/status.json` additions: `expected_nodes: [u16]`, `test_card_id: u32|null`.

- [ ] **Step 1: Failing tests:** `parse_expected_nodes_tolerates_blanks_and_dupes_rejects_garbage` (`"10, 12,,12"` → `[10,12]`; `""` → `[]`; `"10 x"` → `Err` containing `"x"`; `"70000"` → `Err`); `parse_test_card_empty_is_none`; `test_settings_roundtrip` in punch_buffer (set then get; missing key → `None`; overwrite).
- [ ] **Step 2:** Run → FAIL.
- [ ] **Step 3:** Implement; at startup load saved values, else args, into `SharedSettings`; pass it to `web::spawn_server` and the backend loop.
- [ ] **Step 4:** `cargo test -p lora-server` → PASS.
- [ ] **Step 5:** Commit `feat(lora-server): persisted expected-nodes list and test card number`.

### Task 5: lora-server node test punch endpoint and progress tracking

**Files:**
- Modify: `lora-server/src/web.rs` (route), `lora-server/src/backend.rs` (command handling at the `cmd.strip_prefix` chain ~line 690, ack/err handling ~1061 and ~795, PUNCHRX ~939), `lora-server/src/daemon_state.rs` (tracking)

**Interfaces:**
- Consumes: `Setting::TestPunch` (Task 1), `SharedSettings` (Task 4).
- Produces:
  - `pub enum TestPunchState { Commanded, Acked, Received, Failed }` (serialized lowercase) and `pub struct NodeTestPunch { card_id: u32, station: u8, time_s: u32, state: TestPunchState, at: SystemTime }` in `daemon_state.rs`; `DaemonState.node_test_punches: HashMap<u16, NodeTestPunch>` (latest per node).
  - `DaemonState::test_punch_event(&mut self, node: u16, ev: TestPunchEvent)` where `TestPunchEvent = Acked | Failed | PunchReceived { card_id, station, time_s }`; a `PunchReceived` only advances the entry whose card/station/time all match.
  - Daemon command `NODETESTPUNCH <addr> <station>` → builds `TestPunch { card_id: test card, station, time_s: chrono::Local::now() seconds since midnight }`, records `Commanded`, sends through the same path as `SETCFG` (pushes a `PendingCommand`). `CMDOK` for a TestPunch → `Acked`; give-up (`CMDERR`) → `Failed`; an incoming PUNCH from that node → `PunchReceived` per punch.
  - `POST /nodetestpunch` form `addr` (required), `station` (optional, default = addr, must fit u8) → `200 "ok"`; 400 `"set a test card number first"` when no test card; 400 on bad addr/station.
  - `/status.json` addition: `node_test_punches: [{ addr, card_id, station, time_s, state, secs_ago }]`.

- [ ] **Step 1: Failing tests:** in daemon_state: `test_punch_progress_commanded_acked_received` and `test_punch_received_ignores_non_matching_punch`; in web.rs (pure helper `fn node_test_punch_command(form: &HashMap<String,String>, test_card: Option<u32>) -> Result<String, String>` returning the daemon command text): `node_test_punch_refused_without_test_card`, `node_test_punch_station_defaults_to_addr` (`addr=10` → `"NODETESTPUNCH 10 10"`), `node_test_punch_rejects_station_over_255`.
- [ ] **Step 2:** Run → FAIL.
- [ ] **Step 3:** Implement. Reuse the existing in-process backend test harness (see the `SETCFG 10 sf=11` test ~line 2120) for `test_nodetestpunch_sends_command_frame`: sending `NODETESTPUNCH 10 31` with a test card set produces a `CMD 10 <own> testpunch=<card>/31/<t>` send.
- [ ] **Step 4:** `cargo test -p lora-server` → PASS.
- [ ] **Step 5:** Commit `feat(lora-server): send a test punch from a node and track its progress`.

### Task 6: roc-server status data — MeOS polls, unfetched punches, recent punches

**Files:**
- Modify: `roc-server/src/activity.rs` (MeOS poll state), `roc-server/src/store.rs` (queries), `roc-server/src/main.rs` (`handle_roc`, `handle_mip`, rejection paths, `handle_status_json`)

**Interfaces:**
- Produces:
  - `ActivityState.meos: MeosState { last_poll: Option<SystemTime>, protocol: Option<&'static str> /* "roc"|"mip" */, max_last_id: Option<i64>, last_rejected: Option<(SystemTime, String)> }`; `ActivityState::record_poll(&mut self, protocol: &'static str, last_id: i64)` (keeps the max), `record_rejected(&mut self, competition_id: String)`.
  - `Store::latest_id(&self, competition_id: &str) -> Result<Option<i64>>`, `Store::recent(&self, competition_id: &str, limit: usize) -> Result<Vec<RecentPunch>>` with `RecentPunch { id, card_id, station, time_s, source, received_at_unix: i64 }` (from `received_at`), `Store::unfetched(&self, competition_id: &str, after_id: i64) -> Result<(usize, Option<i64>)>` (count, oldest received_at unix).
  - Pure `fn unfetched_summary(max_last_id: Option<i64>, store_result: Option<(usize, Option<i64>)>) -> Option<(usize, Option<i64>)>` — `None` when MeOS hasn't polled since start.
  - `/status.json` additions: `competition_id`, `meos: { last_poll_secs_ago, protocol, last_poll_last_id, last_rejected_secs_ago, last_rejected_competition_id }`, `store: { latest_id, unfetched, oldest_unfetched_secs_ago }` (`unfetched` null before first poll), `recent_punches: [{ id, card, station, time_s, source, received_secs_ago, fetched }]` (last 30, newest first; `fetched` = id ≤ max_last_id).

- [ ] **Step 1: Failing tests:** `record_poll_keeps_max_last_id`; `unfetched_is_none_before_first_poll`; store: `test_unfetched_counts_after_id_and_scopes_competition`, `test_recent_newest_first_limited`.
- [ ] **Step 2:** `cargo test -p roc-server` → FAIL.
- [ ] **Step 3:** Implement; call `record_poll` on every accepted `/roc` and `/mip` poll (parse `lastId`/`lastid` as today), `record_rejected` on the 403 paths.
- [ ] **Step 4:** `cargo test -p roc-server` → PASS.
- [ ] **Step 5:** Commit `feat(roc-server): expose MeOS poll state and recent punches in status.json`.

### Task 7: `dashboard` crate — server, proxy, problem rules

**Files:**
- Modify: `Cargo.toml` (workspace members += `"dashboard"`)
- Create: `dashboard/Cargo.toml`, `dashboard/build.rs` (version, same as roc-server's), `dashboard/src/main.rs` (args, server, routes), `dashboard/src/status.rs` (serde input types), `dashboard/src/rules.rs` (problems), `dashboard/src/version.rs`
- Create placeholder: `dashboard/assets/index.html` (filled in Task 8)

**Interfaces:**
- Consumes: the `/status.json` fields from Tasks 3–6 (deserialize with `#[serde(default)]`/`Option` everywhere so an older service still parses).
- Produces:
  - Args/env: `DASHBOARD_LISTEN` (default `0.0.0.0:8090`), `DASHBOARD_LORA_URL`, `DASHBOARD_ROC_URL` (both required), and one env per threshold: `DASHBOARD_NODE_WARN_SECS`=150, `DASHBOARD_NODE_ALARM_SECS`=300, `DASHBOARD_NEVER_HEARD_GRACE_SECS`=300, `DASHBOARD_PUSH_WARN_SECS`=15, `DASHBOARD_PUSH_ALARM_SECS`=60, `DASHBOARD_MEOS_POLL_WARN_SECS`=45, `DASHBOARD_MEOS_POLL_ALARM_SECS`=120, `DASHBOARD_REJECT_WINDOW_SECS`=120, `DASHBOARD_UNFETCHED_WARN_SECS`=30, `DASHBOARD_UNFETCHED_ALARM_SECS`=90 → `rules::Thresholds`.
  - `rules::problems(lora: Result<&LoraStatus, &str>, roc: Result<&RocStatus, &str>, t: &Thresholds) -> Vec<Problem>`, `Problem { level: Level /* Warn|Alarm, serialized "warn"|"alarm" */, key: String /* "node:12", "lora", "radio", "roc", "push", "meos:poll", "meos:rejected", "meos:unfetched" */, message: String }`, sorted alarm-first.
  - Routes: `GET /` (embedded `assets/index.html`), `GET /api/status` → `{ lora, lora_error, roc, roc_error, problems, fetched_at, lora_url, roc_url }` (`lora_url`/`roc_url` = the configured URLs, for the page's settings links) (each upstream fetched with a 5 s timeout — see the final-review ruling; raw upstream JSON passed through), `POST /api/nodes/<addr>/testpunch` (optional form `station`) → forwards to `<LORA_URL>/nodetestpunch`, returning upstream status and body.
  - Messages (exact copy): `"Node {addr} silent for {duration}"`, `"Node {addr} not heard since start"`, `"lora-server not answering"`, `"Radio not ready"`, `"roc-server unreachable"`, `"{n} punch(es) waiting to reach roc-server for {duration}"`, `"MeOS hasn't polled for {duration}"`, `"MeOS hasn't polled since roc-server started"`, `"MeOS is polling with competition ID \"{got}\", expected \"{want}\""`, `"MeOS hasn't fetched {n} punch(es) for {duration}"`. `{duration}` = `"45 s"` under 120 s, else `"6 min"`.

- [ ] **Step 1: Failing tests** in `rules.rs` (fixtures built in code): one per threshold row — `rules_node_silent_warn_and_alarm` (151 s → warn, 301 s → alarm, 149 s → none), `rules_expected_never_heard_after_grace` (started 299 s ago → none; 301 s → alarm), `rules_unexpected_heard_node_never_alarms_for_that`, `rules_lora_down_marks_nodes_unknown_not_silent` (lora Err → exactly one `"lora"` alarm, no `node:*`), `rules_roc_unreachable`, `rules_push_backlog`, `rules_meos_never_polled`, `rules_meos_rejected_within_window`, `rules_unfetched_none_is_not_a_problem`, `rules_sorted_alarm_first`, `duration_formatting`.
- [ ] **Step 2:** `cargo test -p dashboard` → FAIL.
- [ ] **Step 3:** Implement the crate (mirror `roc-server/src/main.rs`'s tiny_http loop and `build.rs`).
- [ ] **Step 4:** `cargo test -p dashboard` → PASS; `cargo build --workspace` OK; run locally `DASHBOARD_LORA_URL=http://192.168.0.134:8082 DASHBOARD_ROC_URL=http://192.168.0.134:8080 cargo run -p dashboard` and `curl -s localhost:8090/api/status` shows both services and a `problems` array.
- [ ] **Step 5:** Commit `feat(dashboard): add the monitoring service with status rules`.

### Task 8: Dashboard page

**Files:**
- Modify: `dashboard/assets/index.html` (single file: HTML + `<style>` + `<script>`)

**Interfaces:**
- Consumes: `GET /api/status`, `POST /api/nodes/<addr>/testpunch` (Task 7).

- [ ] **Step 1:** Build the page per the spec's layout sketch (§2): banner (green "All OK" / orange / red with one line per problem), node cards (one per expected node ∪ heard node, worst first; level from problems with key `node:<addr>`; shows heard-ago, RSSI, battery, SI, punch count/last punch, "not in expected list" note, *unknown* styling when `lora` is null), the chain row (lora-server → roc-server → MeOS with ✓/✗ and MeOS last poll), waiting counts, recent punches (card · control · time HH:MM:SS · node · ✓ when fetched), settings links (`lora_url`/`roc_url` from `/api/status`). Poll every 3 s with `fetch`; on fetch failure show "dashboard not answering" without clearing the last data. High contrast, large status text, no horizontal scroll at 360 px, `prefers-color-scheme` dark variant.
- [ ] **Step 2:** Test-punch button per node card: disabled with hint when `lora.test_card_id` is null; confirm dialog with editable station (default = addr); after POST, show progress from `lora.node_test_punches` (sent → arrived at base) then `roc.recent_punches` matching card+station+time+source (in roc-server → fetched by MeOS); "no answer from node" after 120 s or on `failed`.
- [ ] **Step 3: Verify** with the dashboard running against the base station: headless Firefox screenshots at 390×1600 and 1280×900 (`firefox --headless --no-remote --profile <tmp> --window-size=... --screenshot ...`), checking no clipped content; stop roc-server's response (point `DASHBOARD_ROC_URL` at a dead port) → banner shows "roc-server unreachable"; point `DASHBOARD_LORA_URL` at a dead port → node cards *unknown*, single "lora-server not answering" line.
- [ ] **Step 4:** Commit `feat(dashboard): race monitoring page`.

### Task 9: Dashboard packaging and deployment

**Files:**
- Create: `dashboard/Dockerfile` (pattern: `roc-server/Dockerfile`, `cargo build --release -p dashboard`, port 8090, no volume), `compose/dashboard.yml` (pattern: `compose/roc-server.yml`, host networking, `restart: always`, `env_file: /etc/dashboard/env`)
- Modify: `roc-server/Dockerfile` (add `COPY dashboard dashboard` — the workspace now lists it and the build fails without it), `compose/all.yml` (include `dashboard.yml`, update header comment), `scripts/deploy.py` (`COMPOSE_FILES["dashboard"]`, `SYNC_PATHS += "dashboard"`, `DASHBOARD_ENV_TEMPLATE` with `DASHBOARD_LISTEN=0.0.0.0:8090`, `DASHBOARD_LORA_URL=http://127.0.0.1:8082`, `DASHBOARD_ROC_URL=http://127.0.0.1:8080`, `validate_dashboard_env` (both URLs present and start with `http://`), env spec for `/etc/dashboard/env`, `verify_dashboard` = GET `/api/status` returns 200 within 60 s, included in `all`)
- Modify: lora-server and roc-server env templates in `deploy.py`: add commented `LORA_DASHBOARD_URL` / `ROC_SERVER_DASHBOARD_URL` (used in Tasks 10–11).

- [ ] **Step 1: Failing tests** in the existing `scripts/test_deploy.py` (follow how it runs today; e.g. `uv run --with pytest pytest scripts/test_deploy.py`): `test_validate_dashboard_env_requires_urls` and `test_plan_env_dashboard_template`.
- [ ] **Step 2:** Run → FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Tests PASS; `podman build -f dashboard/Dockerfile .` and `podman build -f roc-server/Dockerfile .` both succeed locally (or `docker build` if podman is absent).
- [ ] **Step 5:** Commit `build(dashboard): container, compose file and deploy.py support`.

### Task 10: lora-server page polish

**Files:**
- Modify: `lora-server/src/web.rs` (`render_html` and its CSS, ~lines 120–340), `lora-server/src/args.rs` (`LORA_DASHBOARD_URL`, optional)

**Interfaces:**
- Consumes: `/status.json` fields from Tasks 3–5; routes `/setexpectednodes`, `/settestcard`, `/nodetestpunch`.
- Produces: `fn parse_hms(s: &str) -> Option<u32>` in `web.rs` (`"14:32:05"` → 52325; `"7:05"` → 25500 i.e. H:MM → seconds; rejects `"24:00:00"`, `"12:60:00"`, `""`). `/testpunch` accepts either `time_s` (unchanged, for lora-tui) or `time` (HH:MM[:SS]).

- [ ] **Step 1: Failing tests:** `parse_hms_accepts_hms_and_hm`, `parse_hms_rejects_out_of_range`, `testpunch_form_accepts_time_field` (pure helper extracting `(card, station, time_s)` from a form: `time=14:32:05` → 52325; `time_s=100` still works).
- [ ] **Step 2:** Run → FAIL.
- [ ] **Step 3:** Rewrite the page: replace `<meta http-equiv="refresh">` with a script that re-fetches `/status.json` every 5 s and re-renders only the status, nodes and log sections (forms untouched); nodes as cards below 600 px (heard-ago, RSSI, battery, SI, punches, version, a "test punch" button posting to `/nodetestpunch`); long hints shortened to one line with detail in `<details>`; new forms for expected nodes and test card; test punch form with card defaulting to the test card, time defaulting to now (`HH:MM:SS`, filled by the script), station; dashboard link at the top when `LORA_DASHBOARD_URL` is set. Form posts keep returning to the page (`303` redirect to `/` instead of the "Sent. Back" pages).
- [ ] **Step 4:** `cargo test -p lora-server` PASS; screenshot at 390 px and 1280 px against a locally run lora-server (or the deployed one after deploy) — no clipping, forms survive a refresh while typing.
- [ ] **Step 5:** Commit `feat(lora-server): phone-friendly status page`.

### Task 11: roc-server page polish

**Files:**
- Modify: `roc-server/src/main.rs` (`handle_dashboard` HTML/CSS ~lines 420–520), args (`ROC_SERVER_DASHBOARD_URL`, optional)

**Interfaces:**
- Consumes: Task 6's status fields.

- [ ] **Step 1:** Rewrite the page: status (lora-server reachable, competition ID), a MeOS card (last poll, protocol, last lastId, last rejection with the ID it sent), recent punches (card, control, time HH:MM:SS, source, fetched ✓), sources, activity log; JS refresh of these sections instead of meta refresh; phone layout; short hints; dashboard link when configured.
- [ ] **Step 2:** `cargo test -p roc-server` PASS; screenshots at 390/1280 px, no clipping.
- [ ] **Step 3:** Commit `feat(roc-server): phone-friendly status page with MeOS state`.

### Task 12: Deploy and verify end to end

**Files:** none (operations), plus `docs/protocols/lora_online_control_protocol.md` web-API section (new routes from Tasks 4, 5, 7).

- [ ] **Step 1:** Update the protocol doc's "lora-server web API" section with `/setexpectednodes`, `/settestcard`, `/nodetestpunch` and the new `/status.json` fields; commit `docs: document the dashboard-related endpoints`.
- [ ] **Step 2:** Ask the user before deploying (outward-facing). Then `uv run scripts/deploy.py all lora-base-station` (the Pi currently runs a legacy native lora-server; deploy.py migrates it — confirm the user is OK with that first).
- [ ] **Step 3:** Verify: `http://192.168.0.134:8090` shows node 10 with RSSI; set expected nodes `10, 11` → node 11 red after the grace period; set a test card; base-station test punch reaches MeOS (roc-server shows `fetched ✓`).
- [ ] **Step 4:** Ask the user to build and flash `esp32-node`, then press node 10's test-punch button and confirm the four progress steps and the punch in MeOS.
