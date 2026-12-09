# LoRa Gateways (part 1) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** LoRa reaches the LoRa Online Control server only through gateways — the ESP32 firmware in a `gateway` role and a `loc-gateway` program on the Pi — which ack punches, keep them until the server has stored them, and sync with the server over HTTP once a second; every device is set up from an Android phone over Bluetooth.

**Architecture:** A shared, hardware-free crate `loc-gateway-core` holds the sync messages, the persistent punch queue (behind a storage trait), resend dedupe and the gateway's frame decisions; both gateways use it. `loc-server` replaces its wired radio with a `GatewayRadio` fed by `POST /gateway/sync`, so its daemon loop and pages stay as they are. The ESP32 firmware gets a settings model saved in NVS, a gateway run mode, and a Bluetooth LE setup service used by a static Web Bluetooth page.

**Tech Stack:** Rust (loc-server: tiny_http, rusqlite, serde; esp32-node: ESP-IDF std, esp-idf-svc 0.51, NimBLE via `esp32-nimble`), static HTML/JS (Web Bluetooth), Python deploy script, podman compose.

**Spec:** `docs/superpowers/specs/2026-12-09-esp32-lora-gateway-design.md`

## Global Constraints

- Gateway LoRa address default **1**; one gateway per address in part 1.
- Sync: `POST /gateway/sync`, once a second (sooner while punches wait and the last sync succeeded), JSON, header `X-Gateway-Key` = shared key (`LOC_GATEWAY_KEY` on the server).
- A gateway acks a PUNCH addressed to it only after the punch is in its persistent queue; it deletes a punch only when a sync reply lists its seq as stored. Punches are never dropped; other frames are (bounded: 200 frames or 10 min).
- A gateway answers a node's `VERSION <origin> <v>` with `CACK <origin>` itself, at once; it skips the node's 30 s radio-settings check.
- The server sends no PACK/CACK over the air for relayed frames, no beacon (gateways beacon, every 60 s, offset from the sync reply), and has no wired radio, SI reader or `LOC_RESET_PIN`/`LOC_DIO0_PIN`/radio settings.
- Server → gateway commands in the sync reply: `update {force}`, `reboot`, `tx_power {dbm}`; other gateway settings only over Bluetooth.
- Bluetooth UUIDs: service `6e1a0001-5d2b-4c8e-9b3a-7f4e2c1d0a00`, characteristic `settings` `6e1a0001-5d2b-4c8e-9b3a-7f4e2c1d0a01` (read JSON; write JSON chunks of ≤ 180 bytes, then `{"save":true}` commits), characteristic `result` `6e1a0001-5d2b-4c8e-9b3a-7f4e2c1d0a02` (notify: `ok` or a JSON array of error strings).
- Bluetooth LE setup: open for **120 s after every start**, while the device works normally; name `LOC <role> <number>`; no PIN; one JSON settings document read/written; save → validate → NVS → restart. Replaces `wifi_config.rs` (removed).
- Settings (NVS, defaults from the build): `role` (node|gateway), `addr`, `dest` (node), `server_mode` (local|vps), `local_url`, `vps_url`, `vps_key`, `gateway_key`, `wifi` (up to 2 SSID/password), radio (`freq_hz`, `sf`, `bw_hz`, `cr`, `sync_word`, `tx_power_dbm`).
- Pi gateway: `loc-gateway` binary/container, `/etc/loc-gateway/env` (`LOC_GW_*`), queue `/var/lib/loc-gateway/queue.db`.
- No partition-table change (OTA can't apply one): the ESP32 punch queue lives in NVS, capped at **1000 punches**; when full the gateway stops acking new punches (nodes keep them).
- Version 0.6.0 in its own commit at the end; no attribution trailers.

## Review Focus

1. Power cut on a gateway with punches queued → after restart they are uploaded and none lost — Task 1 `queue_survives_reload` + Task 3 / Task 6 store tests.
2. Node resends after a lost ack, when its punch was already confirmed and deleted → not stored twice — Task 1 `resend_after_confirm_is_not_requeued`.
3. Server unreachable long enough to fill the queue → new punches are not acked (nodes keep them), queued ones kept — Task 1 `full_queue_refuses_without_ack`.
4. A sync reply lost after the server stored the punches → the gateway sends the same seqs again → stored once, confirmed again — Task 2 `resent_seq_stored_once`.
5. Wrong or missing gateway key → 401, nothing stored or handed out — Task 2 `sync_requires_key`.

---

### Task 1: `loc-gateway-core` crate

**Files:** Create `loc-gateway-core/{Cargo.toml,src/lib.rs,src/sync.rs,src/queue.rs,src/frames.rs}`; add to workspace members. Dependencies: `serde` (derive), `serde_json` only (builds for ESP-IDF std and the Pi).

**Interfaces — Produces:**
- `sync.rs`: `SyncRequest { gateway: u16, version: String, battery_pct: Option<u8>, punches: Vec<QueuedPunch>, frames: Vec<RelayedFrame>, last_command: u64 }`, `QueuedPunch { seq: u64, src: u16, rssi: Option<i16>, age_ms: u64, hex: String }`, `RelayedFrame { src: u16, rssi: Option<i16>, age_ms: u64, hex: String }`, `SyncReply { stored: Vec<u64>, commands: Vec<OutCommand>, gateway: Vec<GatewayCommand>, unix_ms: i64, utc_offset_s: i32 }`, `OutCommand { id: u64, dest: u16, hex: String }`, `enum GatewayCommand { Update { force: bool }, Reboot, TxPower { dbm: i8 } }` (serde `tag = "cmd"`, snake_case); `to_hex(&[u8]) -> String`, `from_hex(&str) -> Option<Vec<u8>>`.
- `queue.rs`: `trait QueueStore { fn load(&mut self) -> Vec<StoredPunch>; fn save(&mut self, all: &[StoredPunch]) -> Result<(), String>; }`, `StoredPunch { seq: u64, src: u16, rssi: Option<i16>, at_ms: u64, payload: Vec<u8> }`, `PunchQueue<S: QueueStore>::new(store: S, capacity: usize) -> Self`, `push(&mut self, src, rssi, payload: &[u8], now_ms) -> Push { Queued(u64), Duplicate, Full, StoreError }`, `pending(&self, max: usize, now_ms) -> Vec<QueuedPunch>`, `confirm(&mut self, seqs: &[u64])`, `len()`; `MemStore` (Vec, for tests and as a reference). Seqs increase monotonically across reloads (next = max stored seq + 1, kept in the saved data). A payload equal to one queued, or to one of the last 64 confirmed, is `Duplicate`.
- `frames.rs`: `enum Incoming { Punch { origin: u16, dest: u16 }, Version { origin: u16 }, Other }`, `classify(payload: &[u8]) -> Incoming` (PUNCH = tag 0x01, `[tag][origin u16 BE][dest u16 BE]…`; VERSION = text `VERSION <origin> <version>`), `punch_ack(payload: &[u8]) -> Option<Vec<u8>>` (PACK `[0x02][origin u16][card u32]` from the punch's origin and card), `config_ack(origin: u16) -> String` (`CACK <origin>`), `beacon(unix_s: u32, offset_quarters: i8) -> Vec<u8>` (`[0x04][u32 BE][i8]`), `FrameBuffer::new(max_frames: usize, max_age_ms: u64)` with `push(src: u16, rssi: Option<i16>, payload: &[u8], now_ms: u64)` and `drain(now_ms: u64) -> Vec<RelayedFrame>` (age computed at drain).

- [ ] Tests: `sync_json_roundtrip` (a request and a reply with every field; `GatewayCommand::Update{force:true}` serializes as `{"cmd":"update","force":true}`); `hex_roundtrip`; `queue_push_pending_confirm` (two pushes → seqs 1,2; confirm [1] → pending only seq 2); `queue_survives_reload` (push 3 to a `MemStore`, drop the queue, new queue on the same store → pending 3, next push seq 4); `duplicate_payload_not_requeued`; `resend_after_confirm_is_not_requeued` (push, confirm, push same payload → Duplicate); `full_queue_refuses_without_ack` (capacity 2, third → Full, the two kept); `classify_punch_version_other`; `punch_ack_matches_wire` (card 1234 from node 10 → `[2,0,10,0,0,4,210]`); `config_ack_text` (`CACK 10`); `beacon_bytes` (`beacon(1_765_219_445, 4)` = `[4,0x69,0x37,0x1C,0x75,4]`); `frame_buffer_bounds` (201st frame drops the oldest; frames older than 10 min dropped on drain).
- [ ] Run `cargo test -p loc-gateway-core` → FAIL; implement; → PASS. In `loc-server`, add tests `core_encodings_match_server`: `loc_gateway_core::frames::punch_ack(..) == protocol::encode_punch_ack(..)`, `config_ack(10) == Frame::ConfigAck{target:10}.encode()`, `beacon(..) == protocol::encode_beacon(..)` → PASS.
- [ ] Commit `feat: loc-gateway-core, the logic both gateways share`.

### Task 2: Server takes gateways instead of a wired radio

**Files:** Create `loc-server/src/gateways.rs`; modify `web.rs` (route, status `gateways`, Radio page/Monitor lines, gateway actions), `backend.rs` (run with `GatewayRadio`; remove SPI/rppal radio, SI worker, own beacon, base heartbeat leftovers, `/setbasepower` → gateway `tx_power`), `args.rs` (remove `LOC_RESET_PIN`, `LOC_DIO0_PIN`, `LOC_SF/BW_HZ/CR/SYNC_WORD/FREQ/POWER/BEACON_INTERVAL`; add `LOC_GATEWAY_KEY` required), `legacy_env.rs` (drop the removed names), `sportident.rs` (delete), `Cargo.toml` (drop rppal/udev/serialport), `ui.rs`/`bin/lora-tui.rs` (remove the direct-hardware mode), `monitor-rules` (gateway rule: `gateway:<id>` warn when last sync > 30 s, alarm > 120 s, alarm when no gateway has ever synced after 60 s).

**Interfaces — Consumes:** Task 1. **Produces:** `GatewayHub` (`Arc`, shared by web and daemon): `sync(&self, key: &str, req: SyncRequest) -> Result<SyncReply, SyncError>` (`Unauthorized`), `GatewayRadio::new(hub) -> impl Radio` (receive = next relayed frame/punch as `ReceivedPacket`; send = queue an `OutCommand` for every gateway seen in the last 30 s, except PACK (0x02) and `CACK` payloads, which are dropped — the gateway sent them), `hub.mark_stored(gateway: u16, seq: u64)` (called by the daemon after a relayed punch is stored), `hub.gateway_command(gateway: u16, cmd: GatewayCommand)`, `hub.status() -> Vec<GatewayStatus { id, version, last_sync_secs_ago, battery_pct, queued, settings }>`. Sync waits up to 500 ms for the daemon to store the request's punches before replying.

- [ ] Tests: `sync_requires_key` (wrong/missing key → 401 over HTTP, nothing queued); `relayed_punch_stored_not_acked_on_air` (sync with a PUNCH from node 10 for address 1 → store has it, reply `stored` lists its seq, no PACK among the next reply's `commands`); `resent_seq_stored_once` (same seq in two syncs → one row, both replies list it); `relayed_heartbeat_updates_node` (HB frame → node 10 in `/status.json` with last_rssi); `command_goes_to_gateway` (`CFGQUERY 10` → next sync reply has `OutCommand{dest:10, hex of "CFGQUERY 10"}`, ids increase, not repeated once `last_command` ≥ id); `gateway_actions` (POST `/gatewayupdate` `id=1` → reply `gateway: [update{force:false}]`; `/setbasepower` → `tx_power`); `status_lists_gateways` (+ Radio page shows a gateway line); monitor-rules `rules_gateway_silent`. Update every test that used the wired-radio paths.
- [ ] Run `cargo test` → FAIL; implement; → PASS; `cargo clippy` no new warnings; run the binary on a PC (no radio): starts, pages work, `/gateway/sync` with `curl` and the key returns a reply.
- [ ] Commit `feat(loc-server): hear LoRa through gateways; wired radio and SI reader removed`.

### Task 3: Pi gateway `loc-gateway`

**Files:** Create crate `loc-gateway/` (`src/main.rs`, `src/args.rs`, `src/store.rs`, `src/run.rs`, `container/Containerfile`); workspace member. Reuses `sx127x` and the SPI/GPIO setup moved from loc-server's `backend.rs` (`build_sx127x_config`, `RppalPin`, `StdDelay`).

**Interfaces — Consumes:** Task 1. **Produces:** `SqliteStore: QueueStore` (`/var/lib/loc-gateway/queue.db`); `trait GwRadio { fn send(&mut self, dest: u16, payload: &[u8]) -> Result<(), String>; fn receive(&mut self) -> Result<Option<(u16, Option<i16>, Vec<u8>)>, String>; fn set_tx_power(&mut self, dbm: i8) -> Result<(), String>; }` (implemented for the SX127x driver) and `run(radio: &mut dyn GwRadio, client: &mut dyn SyncClient, store: SqliteStore, settings: &GwSettings, clock: &dyn Fn() -> u64)` loop: receive → `classify` → punch for own addr: `push` then (Queued|Duplicate) send `punch_ack`; Full → nothing; Version → send `config_ack` + buffer the frame; Other → buffer; every second `sync`, then transmit commands in order, handle `GatewayCommand` (`reboot` → exit(0) so the container restarts; `tx_power` → radio; `update` → logged "update: use deploy.py" (the Pi updates by deploy)); beacon every `LOC_GW_BEACON_INTERVAL` (60) from system time + offset from the last reply. `trait SyncClient { fn sync(&mut self, req: &SyncRequest) -> Result<SyncReply, String>; }` (ureq impl). Settings `LOC_GW_ADDR` (1), `LOC_GW_SERVER_URL` (`http://127.0.0.1:8080`), `LOC_GW_KEY`, `LOC_GW_RESET_PIN` (25), `LOC_GW_DIO0_PIN`, `LOC_GW_FREQ` (433.92), `LOC_GW_SF` (12), `LOC_GW_BW_HZ` (125000), `LOC_GW_CR` (5), `LOC_GW_SYNC_WORD` (18), `LOC_GW_POWER` (10), `LOC_GW_BEACON_INTERVAL` (60).

- [ ] Tests (fake radio + fake client, like loc-server's `InboxRadio`): `punch_acked_after_queued`, `full_queue_no_ack`, `version_gets_cack`, `confirmed_punches_deleted`, `commands_transmitted_in_order_once`, `server_down_punches_kept` (client errors for 5 syncs, then OK → all punches in that request), `sqlite_store_survives_restart`, `beacon_uses_reply_offset`.
- [ ] Run → FAIL; implement; → PASS; cross-check `cross build -p loc-gateway --target aarch64-unknown-linux-gnu` builds.
- [ ] Commit `feat: loc-gateway, the Pi as a LoRa gateway`.

### Task 4: Deploy the server and the Pi gateway

**Files:** `compose/loc-gateway.yml` (privileged, `/dev`, `/var/lib/loc-gateway`, `/etc/localtime:ro`, env file `/etc/loc-gateway/env`, host network); `compose/loc-server.yml` (drop `/dev`, `/run/udev`, privileged — it needs no hardware now); `scripts/deploy.py` (+ `LOC_GW_ENV` spec/template/validation, targets `loc-server`, `loc-gateway`, `all` = both; migrating 0.5.x: radio settings move from `/etc/loc-server/env` to the new gateway env, a random `LOC_GATEWAY_KEY`/`LOC_GW_KEY` pair generated once); `scripts/test_deploy.py`.

- [ ] Tests: `gateway_template_valid`, `migrate_radio_settings_to_gateway` (0.5.x server env with `LOC_SF=11` etc. → gateway env has `LOC_GW_SF=11`, server env has none of them), `gateway_key_generated_once_and_matches`, `compose_gateway_mounts`, `server_compose_needs_no_devices`, `all_deploys_both`.
- [ ] Run → FAIL; implement; → PASS; commit `feat(deploy): loc-gateway container, radio settings move to the gateway`.

### Task 5: ESP32 settings model

**Files:** Create `esp32-node/src/settings.rs` (pure: struct, JSON, validation) and `esp32-node/src/settings_store.rs` (NVS load/save, defaults from build); modify `build.rs` (defaults: `LOC_ROLE`, `LOC_GATEWAY_KEY`, `LOC_LOCAL_URL` default `http://loc-server.local:8080`, `LOC_VPS_URL`, `LOC_VPS_KEY` from `ota.env`), `config.rs` (`NodeConfig` becomes part of `Settings.radio`; keep its NVS keys so existing nodes keep their values), `main.rs` (use `Settings`); host harness gets `settings.rs`.

**Interfaces — Produces:** `Settings { role: Role, addr: u16, dest: u16, server_mode: ServerMode, local_url: String, vps_url: String, vps_key: String, gateway_key: String, wifi: Vec<WifiNet{ssid,pass}>, radio: RadioSettings{freq_hz,sf,bw_hz,cr,sync_word,tx_power_dbm} }`; `Settings::to_json(&self, hide_secrets: bool) -> String` (secrets as `"•••"` when hidden); `Settings::apply_json(&self, json: &str) -> Result<Settings, Vec<String>>` (unknown keys ignored, `"•••"` keeps the old secret, validation: addr 1–65534, dest ≠ addr, SF 7–12, BW in the supported list, CR 5–8, freq 410–493 or 850–930 MHz, power 2–20, ≤2 Wi-Fi nets, URLs start with http(s)://); `settings_store::{load(nvs) -> Settings, save(nvs, &Settings)}`.

- [ ] Tests (host): `json_roundtrip_hides_secrets`, `apply_keeps_hidden_secret`, `apply_rejects_with_reasons` (dest = addr; SF 13; freq 433920000 → "looks like Hz"), `role_and_mode_parse`, `defaults_from_build_are_valid`.
- [ ] Harness → FAIL; implement; → PASS; build both boards (node behaviour unchanged); commit `feat(esp32-node): settings model kept in NVS`.

### Task 6: ESP32 gateway role

**Files:** Create `esp32-node/src/gateway.rs` (gateway run loop), `esp32-node/src/nvs_queue.rs` (`NvsStore: QueueStore`, punches packed into NVS blobs of 50, cap 1000), `esp32-node/src/net.rs` (Wi-Fi join kept up from `Settings.wifi`, SNTP, `EspSyncClient: SyncClient` with `X-Gateway-Key`, URL from `server_mode`); modify `main.rs` (branch on `role` after hardware setup), `ota.rs` (start an update on an already-connected Wi-Fi, for gateways), `node_status.rs` (gateway OLED lines: `GW <n>`, `WiFi ok/–`, `Srv ok 2s`, `Queue 3`, `BT 1:45`), add `loc-gateway-core` path dependency + `serde_json`.

**Interfaces — Consumes:** Tasks 1, 5. Behaviour as Task 3's run loop (same core calls), plus: `update` → `ota::Updater::start_connected(force)`; `reboot` → restart; `tx_power` → radio + saved setting; no SI thread; skips `CONFIG_VERIFY_WINDOW`; beacon from SNTP time (falls back to the reply's `unix_ms`) and the reply's offset; `server_mode = vps` uses `vps_url`/`vps_key` (connects, but part 2 provides the server).

- [ ] Tests (host, pure parts): `nvs_blob_pack_roundtrip` (the blob packing in a pure fn), `gateway_oled_lines`; the run loop shares Task 3's logic through core, so its decisions are already tested there.
- [ ] Builds: both boards with and without `debug-console`, image ≤ 0x1F0000; bench check by the user (see spec Testing).
- [ ] Commit `feat(esp32-node): gateway role`.

### Task 7: Bluetooth setup on the device

**Files:** Create `esp32-node/src/ble_setup.rs`; delete `wifi_config.rs` and the `wifi-config-portal` feature; `Cargo.toml` (+ `esp32-nimble`, the version matching esp-idf-svc 0.51); `sdkconfig.defaults` (NimBLE enabled, BT controller in BLE-only mode).

**Interfaces — Consumes:** Task 5. **Produces:** `ble_setup::start(settings: &Settings, on_save: impl Fn(Settings) + Send + 'static)` — advertises `LOC <role> <addr>` for 120 s from boot then deinitializes BT; the service and characteristics from Global Constraints (`settings` read: `to_json(true)`; writes assembled up to 2 KB; `result` notifies `ok` or the errors). On a valid save → `settings_store::save` → restart after 1 s.

- [ ] Test (host): `chunk_assembly` (pure: chunks joined, oversize rejected, `{"save":true}` commits); builds both boards, image size within the slot; runs alongside the node/gateway loop (separate thread, no blocking at boot).
- [ ] Commit `feat(esp32-node): Bluetooth setup for the first two minutes`.

### Task 8: Setup page (Web Bluetooth)

**Files:** Create `setup-page/index.html`, `setup-page/manifest.webmanifest`, `setup-page/sw.js` (offline cache), `setup-page/README.md` (how to publish on HTTPS, e.g. GitLab/Codeberg Pages); uses Task 7's UUIDs.

- [ ] Page: Connect (Chrome's device picker filtered on the service UUID) → read settings → a form for the device's role (node: number, target gateway, Wi-Fi; gateway: number, server mode, URLs, keys, Wi-Fi; Advanced: radio, with the "must match everywhere" warning) → Save → shows `ok` or the errors; installable, works offline after the first visit.
- [ ] Checks: `node --check` on the script; a headless render of the form against a mocked `navigator.bluetooth` (fake device returning a settings JSON), screenshots reviewed.
- [ ] Commit `feat: Bluetooth setup page`.

### Task 9: Docs and version

- [ ] Protocol doc: gateway role and address, sync protocol, server without radio, Pi gateway, Bluetooth setup, upgrading from 0.5.x (deploy order: server and gateway together; nodes unchanged); device doc `docs/devices/esp32-s3/gateway.md` (set up a gateway and a node from the phone, bench test). Full check: `cargo test`, deploy tests, node harness, both firmware builds → green.
- [ ] Commit `docs: LoRa gateways`; then `chore: bump version to 0.6.0` (body: server has no radio; radio settings move to the gateway; second container on the Pi).
