# Merge into LoRa Online Control — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** One program `lora-online-control` replaces lora-server, roc-server and the competition monitor (dashboard): one binary, container, settings file, database and address.

**Architecture:** The `lora-server` crate is renamed and absorbs roc-server's store and MeOS formats (`meos/` modules) and the dashboard's page. A received punch goes straight into the MeOS punch table before the ack; the pusher, the punch buffer's outbox, the relay/field-node role and the cross-health checks are deleted. One tiny_http listener serves the Radio, MeOS and Monitor pages, `/roc`, `/mip` and every existing action route; a first-start import carries 0.4.0 data over.

**Tech Stack:** Rust (tiny_http, rusqlite, serde, clap), Python deploy script (pytest), podman compose.

**Spec:** `docs/superpowers/specs/2026-12-09-merge-into-lora-online-control-design.md`

## Global Constraints

- Names: crate/binary/container/compose service `lora-online-control`, lib `lora_online_control`, data dir `/var/lib/lora-online-control`, DB `LOC_DB` default `/var/lib/lora-online-control/loc.db`, env file `/etc/lora-online-control/env`, settings prefix `LOC_` (`DASHBOARD_X` → `LOC_MONITOR_X`), `lora-tui` keeps its name.
- Listen `LOC_LISTEN` default `0.0.0.0:8080`; `LOC_LEGACY_LISTEN` default `0.0.0.0:8082` (empty = off). Pages `/` Radio, `/meos` MeOS, `/monitor` Monitor.
- `/roc` and `/mip` responses byte-for-byte unchanged for the same stored punches.
- A node is acked only after its punch is committed to the DB. No duplicate filtering.
- Base station only: no relay, no outbox of local punches, no `LORA_DEST`/`/setdest`; commands are sent to the target node's address.
- Removed settings: `LORA_PUSH_TO`, `LORA_PUSH_INTERVAL_SECS`, `LORA_ROC_HEALTH_URL`, `LORA_HEALTH_LISTEN`, `LORA_HEALTH_CHECK_INTERVAL_SECS`, `LORA_DASHBOARD_URL`, `LORA_RELAY`, `LORA_DEST`, `ROC_SERVER_LORA_HEALTH_URL`, `ROC_SERVER_DASHBOARD_URL`, `ROC_SERVER_HEALTH_CHECK_INTERVAL_SECS`, `DASHBOARD_LISTEN`, `DASHBOARD_LORA_URL`, `DASHBOARD_ROC_URL`.
- Old setting names are read during 0.5.x when the `LOC_` one is unset, with one warning per old name.
- New firmware's update address uses `:8080`; `:8082` stays served for nodes in the field.
- Version 0.5.0 bumped in its own commit at the end; no attribution trailers in commits.

## Review Focus

1. The DB insert fails (disk full, locked file) → the node gets no ack and resends; the radio loop keeps running and logs the error — Task 3 test `punch_not_acked_when_store_fails`.
2. Only one of the two old databases exists (e.g. a Pi where roc-server never ran) → import what exists, start normally — Task 6 test `import_with_only_lora_buffer`.
3. Port 8082 already taken → log a warning, keep serving on 8080 — Task 4 test `legacy_listener_busy_is_not_fatal`.
4. An env file with both an old and a new name for the same setting → the `LOC_` value wins, no warning for it — Task 5 test `new_name_wins_over_old`.
5. MeOS polls with a competition ID other than the current one → rejected exactly as roc-server did — Task 4 test `roc_rejects_other_competition_id` (moved roc-server test kept green).

---

### Task 1: Rename the crate

**Files:** `git mv lora-server lora-online-control`; modify `Cargo.toml` (workspace members), `lora-online-control/Cargo.toml` (`name = "lora-online-control"`, `[lib] name = "lora_online_control"`, `[[bin]] lora-online-control` from `src/main.rs`, existing `lora-tui` bin kept), every `use lora_server::` / `lora_server::` in the crate, `scripts/deploy.py` (`SYNC_PATHS`, `LORA_IMAGE_CONTEXT`, `SERVICES`, `RUST_TARGETS` binary names), `compose/lora-server.yml` (build context), `lora-online-control/container/Containerfile` (binary name).

- [ ] `cargo test -p lora-online-control` → same 220 pass; `uv run --with pytest pytest -q scripts/test_deploy.py` → 57 pass (adjust tests that name the old path/binary).
- [ ] Commit `refactor: rename the lora-server crate to lora-online-control`.

### Task 2: Move roc-server's store and MeOS formats in

**Files:** Create `lora-online-control/src/meos/{mod.rs,store.rs,roc.rs,mip.rs,activity.rs}` (moved from `roc-server/src/`, with their tests); `lib.rs` gains `pub mod meos;`.

**Interfaces — Produces:** `meos::store::{Store, StoredPunch, CompetitionSummary, RecentPunch}` (API unchanged: `open`, `record(card_id, station, time_s, source, competition_id) -> Result<i64>`, `since`, `get_setting`, `set_setting`, `latest_id`, `unfetched`, `recent`, `competitions`, `clear_competition`, `today`); `meos::roc::render_roc_text`, `meos::mip::render_mip_xml`, `meos::activity::{SharedActivity, new_shared, ...}`.

- [ ] Move the files; their tests run under `cargo test -p lora-online-control meos::` → all pass (same count as roc-server's store/roc/mip/activity tests).
- [ ] Commit `refactor: move roc-server's store and MeOS formats into lora-online-control`.

### Task 3: One database, punches stored once, base station only

**Files:** Modify `backend.rs`, `settings.rs`, `web.rs` (ctx field `store: Option<Arc<Store>>` replaces `punch_buffer`), `args.rs`, `daemon_state.rs`; delete `pusher.rs`, `punch_buffer.rs`, `health.rs`.

**Interfaces — Consumes:** Task 2 `Store`. **Produces:** `WebCtx.store`, `settings::load(store: &Store, …)`, `settings::initial_competition_id(store: &Store, from_args: &str)`; `backend::run_daemon_loop(…, store: Arc<Store>, competition_id: SharedCompetitionId, …)`.

- [ ] Tests (backend, via `run_loop_with` with an in-memory Store):
  - `lora_punch_is_stored_before_ack`: inbox a PUNCH from node 10 (card 1234, station 31, time 36000); wait for log `TX 10 PACK node=10 card=1234`; at that moment `store.since(0, "comp")` has exactly that punch with source `"10"`.
  - `local_and_test_punches_are_stored_directly`: `TESTPUNCH 1234 31 36000` → row with source `"test"`, nothing transmitted except log lines (no `TX … PUNCH`).
  - `punch_not_acked_when_store_fails`: store whose `punches` table was dropped → no `PACK` logged within 1 s, an `ERR` log line, the loop still answers a `PING` afterwards.
  - `commands_go_to_the_target`: `SETTIME 10` → `TX 10 CMD 10 2 siclock=1` (own address 2 in `run_loop_with`) (radio dest = target; update every existing test that expected `TX 1 CMD …`).
  - Removed with their code: relay, `next_local_batch`, `unsent_local`, pusher, health and `/setdest`/`/clearpunch(es)` tests.
- [ ] Run → new tests FAIL; implement (LoRa, local SI and test punches → `store.record(…, &competition_id)`; ack only on `Ok`; drop relay/forwarding, `dest`, local outbox, pusher spawn, health server/checker; settings read/write via `Store::{get,set}_setting`); run `cargo test -p lora-online-control` → PASS, `cargo clippy` no new warnings.
- [ ] Commit `feat: store punches once in the MeOS table, base-station role only`.

### Task 4: One web server — MeOS routes, three pages, merged status

**Files:** Modify `web.rs`, `page.html` (nav), `args.rs` (`listen`, `legacy_listen`); create `src/meos_page.html` (from roc-server's `page.html`) and `src/monitor_page.html` (from `dashboard/assets/index.html`); delete crates `roc-server/` and `dashboard/` (workspace members, `monitor-rules` stays); modify `monitor-rules` only if the merged JSON needs it.

**Interfaces — Consumes:** Tasks 2–3. **Produces:** routes `GET / /meos /monitor /status.json /roc /mip /health`, `POST /setcompetitionid /clearcompetition` + all existing Radio routes; `/status.json` adds `meos` (roc-server's former status object) and `problems` (`[{level, key, message}]` from `monitor_rules::rules::problems` with the `LOC_MONITOR_*` thresholds), drops `roc_reachable` and `push`; `web::serve(listen: &str, legacy_listen: Option<&str>, ctx)`.

- [ ] Tests (web.rs, real HTTP like the existing ones):
  - `roc_and_mip_match_roc_server`: the moved roc-server `/roc` and `/mip` tests, now against this server, same bodies.
  - `roc_rejects_other_competition_id`: moved test kept.
  - `pages_and_nav`: `/`, `/meos`, `/monitor` → 200 HTML, each containing links to the other two.
  - `status_has_meos_and_problems`: node 10 last heard 400 s ago, expected `[10]` → `problems[0] = {level:"alarm", key:"node:10", …}`; `meos.store` present; no `roc_reachable`/`push` keys.
  - `set_competition_id_once`: `POST /setcompetitionid competition_id=x` → `/status.json` `competition_id == "x"`, store setting `x`, `/roc?…competition x` accepted.
  - `legacy_listener_serves_the_same`: `/status.json` on the legacy port equals the main one.
  - `legacy_listener_busy_is_not_fatal`: legacy port pre-bound → main port still serves, a warning logged.
- [ ] Run → FAIL; implement (Monitor page fetches `/status.json` and calls the Radio/MeOS routes directly; `/api/*` gone); run `cargo test` (workspace) → PASS; render check of the three pages in a browser.
- [ ] Commit `feat: one web server with Radio, MeOS and Monitor pages`.

### Task 5: Settings `LOC_*` with old names still read

**Files:** Modify `args.rs` (every `env = "LORA_…"` → `"LOC_…"`, thresholds `LOC_MONITOR_*` from the dashboard's `Args`), `main.rs` (env file `/etc/lora-online-control/env`); create `src/legacy_env.rs`.

**Interfaces — Produces:** `legacy_env::LEGACY_NAMES: &[(&str /*new*/, &str /*old*/)]`; `legacy_env::apply(get: impl Fn(&str) -> Option<String>) -> (Vec<(String, String)> /*to set*/, Vec<String> /*old names used*/)` (pure; main sets the vars and logs one warning per old name before `Args::parse`).

- [ ] Tests: `old_name_used_when_new_unset` (`LORA_SF=11` only → sets `LOC_SF=11`, reports `LORA_SF`); `new_name_wins_over_old` (both set → nothing set, nothing reported); `dashboard_names_map_to_monitor` (`DASHBOARD_NODE_WARN_SECS` → `LOC_MONITOR_NODE_WARN_SECS`); `roc_names_map` (`ROC_SERVER_COMPETITION_ID` → `LOC_COMPETITION_ID`, `ROC_SERVER_DB` → `LOC_ROC_IMPORT_DB` — the import source, Task 6); `removed_settings_are_not_mapped` (`LORA_PUSH_TO` → nothing).
- [ ] Run → FAIL; implement; → PASS; commit `feat: LOC_ settings, old names still read during 0.5.x`.

### Task 6: First-start import of 0.4.0 data

**Files:** Create `src/import.rs`; modify `backend.rs` (call before opening the Store), `args.rs` (`LOC_ROC_IMPORT_DB` default `/var/lib/roc-server-import/punches.db`, `LOC_LORA_IMPORT_DB` default `/var/lib/lora-server/punches.db`).

**Interfaces — Produces:** `import::import_legacy(new_db: &Path, roc_db: Option<&Path>, lora_db: Option<&Path>) -> anyhow::Result<Option<ImportReport>>` (`None` when `new_db` exists or neither old file exists); `ImportReport { roc_punches: usize, lora_unpushed: usize, competition_id: String, lora_competition_id: Option<String> /* Some when it differed */ }`. Writes to `new_db` + `.importing` and renames on success, so a failure leaves no `new_db`.

- [ ] Tests (temp dirs, old DBs created with the old schemas' SQL):
  - `roc_ids_and_fetch_state_preserved`: roc rows ids 1,2,5 → same ids/fields in new DB; next `record` gets id 6.
  - `unpushed_lora_rows_go_under_roc_competition`: roc `competition_id=a`, lora buffer 2 unsent + 1 sent, lora setting `b` → 2 new rows with `competition_id=a`; report `lora_competition_id == Some("b")`.
  - `import_with_only_lora_buffer`: no roc file → unsent rows under lora's ID; report has `roc_punches == 0`.
  - `skipped_when_new_db_exists` → `Ok(None)`, new DB untouched.
  - `corrupt_old_file_refuses_and_leaves_nothing`: roc file = random bytes → `Err`, no `new_db`, no `.importing` left.
  - Settings carried: `expected_nodes`, `test_card_id`, `base_tx_power_dbm` from lora, `competition_id` from roc.
- [ ] Run → FAIL; implement (one transaction; `sqlite_sequence` set so AUTOINCREMENT continues; old files opened read-only); → PASS; startup logs the report; commit `feat: import lora-server and roc-server data on first start`.

### Task 7: Deploy, compose, firmware update port

**Files:** Modify `compose/` (new `lora-online-control.yml`; `all.yml` includes only it; delete `roc-server.yml`, `dashboard.yml`, `lora-server.yml`), `lora-online-control/container/Containerfile`, `scripts/deploy.py`, `scripts/test_deploy.py`, `esp32-node/ota.env.example`, `esp32-node/build.rs` (default `:8080`); tell the user to change their git-ignored `esp32-node/ota.env`.

**Interfaces — Produces (deploy.py):** `LOC_ENV_TEMPLATE`, `validate_loc_env(values) -> (errors, warnings)`, `migrate_env(lora: str | None, roc: str | None, dashboard: str | None) -> str` (renamed per Task 5's table, removed ones dropped, roc's competition ID wins), `OLD_CONTAINERS = ("lora-server", "roc-server", "dashboard")`, target `lora-online-control` (and `all`).

- [ ] Tests (pytest): `migrate_env_renames_and_drops` (old three → `LOC_SF`, `LOC_COMPETITION_ID` from roc, `LOC_MONITOR_NODE_WARN_SECS`, no `LORA_PUSH_TO`); `migrate_env_roc_competition_id_wins`; `compose_mounts` (service mounts `/dev`, `/run/udev:ro`, `/etc/localtime:/etc/localtime:ro`, `/var/lib/lora-online-control`, `/var/lib/lora-server:ro`, `roc-server-data:/var/lib/roc-server-import:ro`); `ota_example_uses_8080`; `refuses_split_hosts` (an old env naming a non-local `LORA_PUSH_TO`/`DASHBOARD_LORA_URL` host → error explaining the manual move); firmware dir `/var/lib/lora-online-control/firmware`.
- [ ] Run → FAIL; implement (deploy stops and removes old containers before starting the new one, keeps old env files and volumes, verifies `GET /health` on :8080); → PASS; `deploy.py all lora-base-station --dry-run` output reviewed; build both firmware images; commit `feat(deploy): one lora-online-control service, env migration, update port 8080`.

### Task 8: lora-tui, docs, version

**Files:** `ui.rs`/`app.rs` (default server `http://127.0.0.1:8080`), README, `docs/protocols/lora_online_control_protocol.md` (web API, competition monitor, settings; "Upgrading to 0.5.0": host effects, MeOS address unchanged on a Pi, nodes keep updating via :8082), device docs naming lora-server/roc-server, `VERSION` → `0.5.0`.

- [ ] Test `tui_default_server_is_8080`; full check: `cargo test`, deploy tests, node host harness, both firmware builds → green.
- [ ] Commit docs `docs: LoRa Online Control`; then `chore: bump version to 0.5.0` (body: merged services, renamed settings, ports, containers).
