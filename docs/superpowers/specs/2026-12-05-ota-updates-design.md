# Node firmware updates over Wi-Fi, triggered over LoRa — design

Date: 2026-12-05. Status: draft for approval.

## Intent

Today every esp32-node update means fetching the node and flashing it over
USB. The operator wants to update nodes **at home, over the home Wi-Fi**,
started from lora-tui or the lora-server page with a LoRa command, so a
firmware change (including new Wi-Fi details) reaches all nodes without
cables.

## Goals

1. A LoRa command makes a node fetch newer firmware from lora-server over
   Wi-Fi, install it and restart; for one node or all known nodes.
2. A bad update can't brick a node: it falls back to the previous firmware.
3. The operator sees each node's progress (requested → acked → checking →
   downloading → updated to X / up to date / failed: reason) in lora-tui and
   on the lora-server page.
4. Publishing a build to the base station is one `deploy.py` command.

## Non-goals

- Updates in the field / away from home Wi-Fi (no Pi hotspot).
- Delivering firmware over LoRa (≈540 bit/s at SF11 → 60+ h per node with
  the 10 % duty cycle).
- Firmware signing or Secure Boot (user's choice: trust the home network;
  only integrity is checked).
- Updating lora-server / the Pi (deploy.py already does that).
- Wi-Fi details set at runtime (user's choice: compiled in).

## Anti-goals

- A node losing punches it hasn't delivered yet because of an update.
- A node ending up on firmware that can't do OTA itself (would need USB
  again) — e.g. a build without Wi-Fi details being published.
- The LoRa command deciding *what* gets installed or *from where* (anyone can
  transmit on 433 MHz; the trigger may only make a node check).
- Wi-Fi left on after an update attempt, success or not.
- Breaking older nodes or older lora-server versions (they must just not
  answer / ignore the new frames).

## Constraints

- ESP32 firmware can't be built or run here; the user builds and flashes.
  The first OTA-capable firmware goes on over USB.
- Dev board (diymore ESP32-S3-Zero, ESP32-S3FH4R2) has **4 MB** flash; the
  new PCB's WROOM-1-N8R2 has 8 MB. Both run the same build.
- `esp32-node/sdkconfig.defaults` has no partition table or flash-size
  setting today. The current release build uses the default single-app
  layout (`nvs` 0x9000/0x6000, `phy_init` 0xF000/0x1000, `factory`
  0x10000/0x100000), and its app image is **0.67 MB** (measured
  2026-12-05 with `espflash save-image`), so a 1.94 MB slot has ample room
  for the added Wi-Fi/HTTP/OTA code.
- The node already has Wi-Fi code: `wifi_config.rs` (the old config
  portal, behind the disabled `wifi-config-portal` feature) — reuse its
  station setup where it fits.
- The node's pending-punch queue lives in PSRAM and does not survive a
  restart (same as a reboot today).
- lora-server's web server is `tiny_http` on 8082; `/var/lib/lora-server`
  is a host volume that survives redeploys (`compose/lora-server.yml`).
- Existing patterns to mirror: `CMD <target> <commander> <setting>` +
  `ACK`, `Setting::Reboot` (apply-immediately tier), `VERSION <origin>
  <ver>` boot announcement, `RebootState` in `daemon_state.rs`,
  `/reboot` route, lora-tui `r` key with y/n confirm.
- SemVer rules in `CLAUDE.md`; this is a new feature → MINOR bump.

## Approaches considered

1. **LoRa trigger, node pulls from lora-server (chosen).** Wi-Fi is on only
   for the minutes of an update; the operator decides when; the node does
   the work and needs no inbound connections.
2. Nodes check for updates on their own at boot or on a timer — no operator
   control over timing, Wi-Fi on for nothing in the field.
3. lora-server pushes firmware to a web server on each node — node must run
   a server and be reachable at a changing IP for the whole window.

## Design

### 1. Radio protocol (lora-server + esp32-node `protocol.rs`)

- **Trigger:** new `Setting::Update { force: bool }` in the apply-immediately
  tier, wire `update=1` or `update=force`. Sent as `CMD <target> <commander>
  update=1`; node replies `ACK` as for any command, then starts the update
  in the background.
- **Progress:** new node → base text frame `OTA <origin> <state> [detail]`:

  | state | detail | meaning |
  |---|---|---|
  | `checking` | – | Wi-Fi joined, asking lora-server |
  | `uptodate` | server version | nothing newer (and not forced) |
  | `downloading` | new version | writing to the spare slot |
  | `failed` | reason: `disabled`, `busy`, `wifi`, `server`, `download`, `verify`, `timeout` | Wi-Fi off, node carries on with its current firmware |

  Success needs no frame: the node restarts and its boot `VERSION`
  announcement (existing, acked) carries the new version.
- An old node ignores `update=…` (unknown setting → no ACK → "no answer");
  an old lora-server ignores `OTA` frames. No deploy order required.

### 2. Node (esp32-node)

- **Partition table** (`esp32-node/partitions.csv`, referenced from
  `sdkconfig.defaults`, flash size 4 MB so one build fits both boards):
  `nvs` 0x9000/0x6000 (same place and size as today's default, so stored
  settings should survive), `otadata` 0xF000/0x2000, `phy_init`
  0x11000/0x1000, `ota_0` 0x20000/0x1F0000, `ota_1` 0x210000/0x1F0000 (ends
  at exactly 4 MB). App rollback enabled
  (`CONFIG_BOOTLOADER_APP_ROLLBACK_ENABLE=y`).
- **Build-time settings**, read by `build.rs` from a git-ignored
  `esp32-node/ota.env` (or the environment) and compiled in:
  `OTA_WIFI_SSID`, `OTA_WIFI_PASS`, optional `OTA_WIFI_SSID2` /
  `OTA_WIFI_PASS2` (second network, so a router change can be prepared),
  `OTA_BASE_URL` (default `http://lora-base-station.local:8082`, mDNS; an
  IP URL works as fallback). Without an SSID the build still works but the
  node answers `failed disabled`.
- **On `update`** (in its own thread; the main loop — radio, SI master,
  heartbeats — keeps running):
  1. Refuse with `failed busy` if the punch queue (queued + awaiting ack) is
     not empty or the node is in settings mode, even when forced. An
     `update` arriving while an update is already running is acked and
     otherwise ignored (so a retried command can't start a second one).
  2. Send `checking`; start Wi-Fi (station), try network 1 then 2, 20 s
     each → else `failed wifi`.
  3. `GET <base>/firmware/esp32-node` → one text line `<version> <size>
     <sha256-hex>`; error → `failed server`.
  4. Compare SemVer precedence (build metadata ignored) with the running
     version. Not newer and not forced → `uptodate <version>`.
  5. Send `downloading <version>`; stream `GET <base>/firmware/esp32-node.bin`
     in chunks straight into the spare slot (`esp-idf-svc` OTA API),
     hashing as it goes; error → `failed download`. Size or SHA-256 mismatch,
     or ESP-IDF rejecting the image → `failed verify` (slot discarded).
  6. Mark the new slot for next boot, stop Wi-Fi, restart.
  - Whole attempt capped at 3 min → `failed timeout`. Every failure path
    stops Wi-Fi and leaves the running firmware untouched.
- **After an OTA restart** the new firmware is "pending verify": it marks
  itself valid once the radio is up and the main loop is running. A crash,
  panic or watchdog reset before that → bootloader returns to the previous
  slot on the next boot (then its `VERSION` shows the old version).

### 3. lora-server

- **Firmware store:** `LORA_FIRMWARE_DIR` (new setting, default
  `/var/lib/lora-server/firmware`) holding `esp32-node.bin` and
  `esp32-node.version` (one line `<version> <size> <sha256-hex>`).
- **Routes (read-only, served as today on 8082):**
  `GET /firmware/esp32-node` → the version line (404 if none);
  `GET /firmware/esp32-node.bin` → the file streamed, `Content-Length` set.
- **Trigger:** daemon command `UPDATE <addr> [force]`; `POST /update` with
  `addr` = a node address or `all`, optional `force=1`. `all` = every node
  in the node list, sent one command at a time through the normal command
  queue (so the duty-cycle limits apply as for any command).
- **State per node** in `DaemonState`, in `/status.json` under the node
  (additive): `update: {state, detail, target_version, secs_ago}` with
  states `requested`, `acked`, `checking`, `downloading`, `updated`,
  `uptodate`, `rolled_back`, `failed`, `no_answer`. `updated` / `rolled_back`
  are set from the boot `VERSION` after `downloading`: new version →
  updated, unchanged → rolled back. `/status.json` top level gains
  `firmware: {version}` (or null) for the UIs.
- **UIs:** lora-server page shows the published firmware version, an
  "Update" button per node card and "Update all" (both with confirmation,
  "force" as a checkbox); lora-tui gains `u` on the selected node (y/n
  confirm) and `/update <addr|all> [force]`, and shows the update state in
  the node details pane. The competition monitor shows nothing new.

### 4. deploy.py

New target `esp32-node`: builds the firmware locally (`cargo build
--release` in `esp32-node/`), turns it into an app image with `espflash
save-image --chip esp32s3`, writes the version line (VERSION + git sha,
size, SHA-256) and copies both files into `LORA_FIRMWARE_DIR` on the host.
It **refuses** if `esp32-node/ota.env` has no `OTA_WIFI_SSID` (a build
without it would strand updated nodes on USB) or if the image exceeds the
slot size (0x1F0000). Skips the copy when the host already has the same
version line.

### 5. Docs and version

Protocol doc: `update=` setting, `OTA` frame, states, rollback, the
firmware routes. `esp32-node` README/notes: `ota.env` format, first USB
flash with the new partition table. MINOR version bump when built.

## Testing

- lora-server: unit tests for `update=1`/`update=force` and every `OTA`
  frame (parse/encode, malformed input rejected), the update state machine
  in `DaemonState` (including `updated` vs `rolled_back` from `VERSION`,
  `no_answer` timeout), the firmware routes and `POST /update` against a
  real server (file present / absent, `all`).
- esp32-node: host tests in `protocol.rs` for the new setting and frame,
  and the version-line parse + SemVer comparison as pure functions.
- deploy.py: tests for the refusal cases and the version line.
- Live (user): flash the first OTA build over USB, publish a newer version,
  update one node, then "all"; force-reinstall; pull the Wi-Fi plug for a
  `failed wifi`; queue a punch for `failed busy`.

## Left to the builder

- Wi-Fi and download chunk sizes, exact timeouts within the 3 min cap, how
  long `no_answer` waits for the ACK (mirror reboot).
- Whether the update thread needs its own stack size setting.
- Adding ESP-IDF's mdns component (managed component) for `.local` lookup.
- Page and lora-tui wording and layout.

## Calls I made (for the user to check)

- One 4 MB partition layout for both boards (1.94 MB per slot); the 8 MB
  board leaves half its flash unused until a later USB re-flash enlarges it.
- `busy` refuses even with `force` — punches always win.
- "Update all" goes node by node through the command queue, not as a
  broadcast frame.
- deploy.py builds the firmware itself and refuses builds without Wi-Fi
  details.
- Progress as short text frames, plain-text version line instead of JSON
  (no JSON parser on the node).
