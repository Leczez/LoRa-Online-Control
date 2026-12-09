# LoRa gateways, part 1: ESP32 and Pi gateways, Bluetooth setup, local server — design

Date: 2026-12-09. Status: draft for review (agreed in conversation).

## Intent

The base station's radio moves off the Raspberry Pi onto the same ESP32 device
the punch nodes use, configured as a **LoRa gateway**: cheaper than a Pi, no
overheating, battery powered so it can be placed for coverage. This is part 1
of three:

1. **Gateways + the local server accepting them directly** (this design): the
   ESP32 gateway firmware, and a gateway program for the Raspberry Pi with its
   wired radio (used until the new hardware is proven). The LoRa Online
   Control server (`loc-server`) keeps all the logic, pages and MeOS, and
   hears LoRa only through gateways.
2. A **VPS relay**: remote gateways on 4G sync to it; it stores and forwards
   frames and commands; the local server pulls from it. Nothing else (no
   pages, no node logic).
3. **Several gateways at once**: a command goes via the gateway that hears its
   node best, per-gateway health, duplicate punches filtered.

The local server stays the one place where every node and its health show up.

## Goals

1. One esp32-node firmware with a **role** setting: punch node or gateway.
2. A gateway acks its nodes' punches itself, keeps them in flash until the
   server confirms them, sends the beacon, passes every other frame to the
   server and transmits the server's commands.
3. Gateway ↔ server: **HTTP sync once a second** (the gateway posts what it
   heard; the reply confirms stored punches and carries commands).
4. Every device is set up from an **Android phone over Bluetooth** during the
   first 2 minutes after power-on: role, node number, which gateway a node
   sends to, the gateway's server (local/VPS, addresses, VPS key), Wi-Fi
   networks, radio settings (advanced). Saved in flash, kept across firmware
   updates; the build only supplies defaults.
5. `loc-server` accepts gateways and treats each as its radio; its own wired
   radio and SI reader are removed — every frame arrives through a gateway.
6. `loc-gateway`: a gateway program for the Pi (wired SX127x), same behaviour
   and sync protocol as the ESP32 gateway, configured through its env file
   and deployed by `deploy.py`. The gateway logic both share (punch queue,
   resend dedupe, sync messages) is one Rust library.

## Non-goals

- The VPS relay (part 2) and several gateways (part 3). The VPS mode is
  already a setting, but connecting to a VPS comes with part 2.
- A gateway that is also a control (reading its own SI master): a gateway is
  only a gateway.
- An iPhone app; a native Android app.
- 4G hardware on the board.

## Anti-goals

- A punch lost between node, gateway and server (power loss, reboot, Wi-Fi
  drop): custody passes only on confirmation.
- A device that needs reflashing to change its role, number, target gateway,
  server or Wi-Fi.
- Setup that needs a laptop, a cable, a PIN or a working network.
- Breaking deployed 0.5.x nodes and servers: gateways speak the existing LoRa
  protocol to nodes; a server without gateways works as today.

## Constraints

- esp32-node: ESP-IDF std Rust, boards `board-proto` (diymore ESP32-S3-Zero +
  RFM96, no OLED) and `board-pcb-v1` (WROOM-1-N8R2 + Ra-01S); OTA slots 0x1F0000
  (images ~1.35 MB today); settings in NVS (`NodeConfig`: addr, dest, freq,
  sync word, SF, BW, CR; TX power separately); a 2-minute boot-time Wi-Fi
  setup portal exists behind `wifi-config-portal` (off by default) and is
  replaced by this design.
- Wi-Fi details for OTA are compiled in from `ota.env` today; they become
  setting defaults.
- `loc-server` (0.5.0): tiny_http (one request at a time per listener),
  SQLite store where MeOS reads, `run_daemon_loop` owns one `Radio`
  (wired SX127x). Punches are acked after they are stored.
- LoRa wire protocol: PUNCH 0x01, PACK 0x02, HB 0x03, BEACON 0x04 (binary),
  text frames for commands/replies; nodes accept a command by the target in
  the frame, not the radio address.
- Web Bluetooth works only in Chrome on Android/desktop and only on pages
  served over HTTPS (or localhost).
- EU 433 MHz duty cycle 10 %; SF12 frames ~1–1.5 s on air.

## Approaches considered

- Gateway ↔ server transport: **(A) HTTP sync every second (chosen)** — plain
  HTTP the server already speaks, works through 4G/routers/proxies and
  unchanged for the VPS later; ≤1 s extra command latency. (B) WebSocket —
  instant, but a second server library, its own port, reconnect logic on
  both sides.
- Pi during the transition: (1) the server keeps its wired radio alongside
  gateways — two ways for frames to arrive; **(2) the Pi runs its own gateway
  program (chosen by the user)** — the server needs no radio and runs on any
  computer; the shared gateway logic is a library so it isn't written twice.
- Setup: **Bluetooth from a phone web page (chosen)**; compiled-in settings,
  Wi-Fi hotspot portal, USB tool and remote config were considered.
- Server choice on the gateway: **explicit setting (chosen)**, not an
  automatic local-then-VPS fallback.

## Design

### 1. Roles

`role` setting: `node` (today's behaviour) or `gateway`. A gateway runs no SI
reader and sends no heartbeat as a node; it shows its own state on the OLED
(Wi-Fi, server reachable, punches waiting, last sync).

### 2. Gateway behaviour

- **Address:** a gateway uses LoRa address **1 by default** — what every
  deployed node already sends to (`dest=1`) — so 0.5.x nodes work with it
  without being reconfigured. Part 1 runs **one gateway per address**: the
  Pi gateway or an ESP32 gateway at a time, never both on address 1 (they
  would both ack and relay the same frames). Several gateways come in part 3.
- **Radio settings check:** a gateway skips the nodes' "fall back to the
  standard radio settings if not confirmed within 30 s" check — it defines
  the network. It answers a node's boot `VERSION` with `ConfigAck` itself,
  right away (like its punch acks), so nodes keep their settings even while
  the server is unreachable; the `VERSION` is also passed to the server.

- **Punches:** a PUNCH addressed to the gateway's address (nodes' `dest`) is
  written to a flash queue (NVS or a small dedicated partition — builder's
  call, must survive reboot and power loss), then acked over LoRa (PACK, as
  `loc-server` does today). A resend of an already-queued punch (lost ack) is
  acked again and not queued twice (same origin, card, punches).
- **Other frames** it hears (HB, CFG/STAT/PONG/ACK/OTA/SICLOCK/VERSION …) are
  queued in RAM with RSSI and receive time and sent on the next sync; dropped
  after a bounded size/age if the server is unreachable (health is live
  data; punches are not).
- **Beacon:** the gateway sends the binary beacon every 60 s (setting) from
  its own clock, set by SNTP over Wi-Fi (falls back to the server's time in
  the sync reply when SNTP fails).
- **Commands:** frames the server hands it in a sync reply are transmitted
  as-is, in order, respecting airtime (one at a time, no overlap with its
  own beacon).

### 3. Sync protocol (gateway → server)

`POST /gateway/sync` once a second (sooner when punches are waiting and the
last sync succeeded), JSON:

- request: gateway id (its node number), firmware version, battery, the
  oldest unconfirmed punches (with a per-gateway sequence number each), the
  other frames since the last sync (bytes as hex, RSSI, age), and the
  highest command id it has transmitted;
- reply: the punch sequence numbers the server has **stored** (the gateway
  deletes those from flash), commands to transmit (id, destination address,
  frame bytes), commands **for the gateway itself** (update its firmware,
  reboot, set TX power), and the server's time and UTC offset (for the
  beacon; SNTP gives UTC only).

Authentication: a shared gateway key (a setting; the server's in
`LOC_GATEWAY_KEY`), sent as a header. Plain HTTP on the local network in
part 1; HTTPS comes with the VPS in part 2.

### 4. Local server (`loc-server`)

- New route `POST /gateway/sync` (same web server). Relayed frames go
  through the same handling as frames from the wired radio — node health,
  replies, the Monitor — with one difference: a relayed punch is stored but
  **not acked over the air** (its gateway already did).
- Commands for nodes: queued for every connected gateway (part 1: normally
  one); retries and "no answer" as today.
- **Managing gateways:** the Radio page and lora-tui can update a gateway's
  firmware (it downloads the same per-board image nodes use, over its Wi-Fi,
  between syncs), reboot it and set its TX power — through the sync reply.
  Its other settings (role, number, server, Wi-Fi, radio) are shown, but
  changed only over Bluetooth in part 1.
- Status: a `gateways` list in `/status.json` (id, last sync, battery, queue
  length, version, settings) and a line per gateway on the Radio page and Monitor
  (warning when a gateway hasn't synced for 30 s).
- The wired radio, the SI reader and their settings (`LOC_RESET_PIN`,
  `LOC_DIO0_PIN`, the radio settings move to the gateways) are removed; the
  server runs on any computer (the Pi itself, a laptop, a mini PC). Its own
  beacon goes too: gateways send beacons. `/setbasepower` becomes a gateway
  setting (part 1: it applies to the gateway(s), sent in the sync reply).
- The direct-hardware lora-tui mode (radio wired to the machine running
  lora-tui) goes with the wired radio; lora-tui attaches over HTTP only.

### 5. Pi gateway (`loc-gateway`)

- A Rust program in the workspace using the existing SX127x driver
  (`sx127x`, the Pi's RFM96 over SPI) and the shared gateway library; punch
  queue in a small SQLite file (`/var/lib/loc-gateway/queue.db`).
- Settings in `/etc/loc-gateway/env` (`LOC_GW_*`: node number, server URL,
  gateway key, radio settings, TX power, beacon interval); its own container
  `compose/loc-gateway.yml`; `deploy.py` targets `loc-gateway` and `all`
  (server + gateway on one Pi). Clock from the Pi's NTP.
- No Bluetooth and no OLED; its state shows on the server's pages like any
  gateway.

### 6. Bluetooth setup

- For the first 2 minutes after **every start** (power-on or any restart)
  every device (node or gateway) advertises over Bluetooth LE (NimBLE) as
  `LOC <role> <number>`, **while working normally**: a node reads punches
  and a gateway acks and syncs during the window, so a restart mid-race
  costs nothing. The OLED (pcb-v1) shows a countdown (`BT setup 1:45`); the
  prototype board has no OLED, its setup window is simply the first two
  minutes. No PIN: physical presence at power-on
  is the protection. Then Bluetooth is turned off until the next restart.
- One GATT service: read the current settings and version, write new
  settings (one JSON document), which are validated, saved to NVS, and the
  device restarts.
- Settings: role, node number, target gateway (nodes), server mode
  local/VPS, local server URL, VPS URL and key, gateway key, up to two Wi-Fi
  networks, radio settings (advanced).
- **Setup page:** a static web page using Web Bluetooth, hosted on HTTPS
  (e.g. GitLab/Codeberg Pages, later the VPS) and installable on the phone
  so it works offline afterwards. Shows the settings for the device's role,
  warns that radio settings must match everywhere.
- Replaces `wifi_config.rs`'s Wi-Fi portal (removed).

### 7. Docs and version

Protocol doc: gateway role, sync protocol, Bluetooth setup. A how-to for
setting up a gateway and a node from the phone. Version 0.6.0:
breaking for the server's settings (radio settings move to the gateway) and
deploy (a second container on the Pi), noted with the upgrade steps; nothing
changes for nodes in the field.

## Testing

- Host-tested pure parts (node): settings JSON validation, the punch queue
  (persist, confirm, dedupe on resend), sync request/reply encoding, frame
  queue bounds.
- Shared gateway library: host-tested once, used by both gateways.
- Pi gateway: the queue in SQLite, the radio loop against a fake radio (the
  existing `InboxRadio` test pattern).
- Server: `/gateway/sync` (auth, stored punches confirmed, relayed punch not
  acked over the air, commands handed out and tracked, relayed heartbeats
  update node health, gateways in status).
- Builds for both boards with Bluetooth, image within the OTA slot.
- Bench (user): the Pi as gateway first (works before new hardware), then a
  prototype unit as gateway, a node sending to it, punches
  reaching MeOS, config query and set SI clock through the gateway, power
  cut on the gateway with punches queued, setup from the phone.

## Left to the builder

- Flash queue layout; JSON field names; sync interval tuning and backoff.
- Where the setup page's source lives in the repo and how it's published.

## Calls I made (for the user to check)

- Other frames are dropped after a bound if the server is unreachable;
  punches never are.
- A gateway's clock comes from SNTP, falling back to the server's time.
- The gateway key is one shared key for all gateways.
- The server's own wired radio, SI reader and beacon are removed; the Pi
  becomes a gateway.
- The existing Wi-Fi setup portal is removed.
- Version 0.6.0.
- Gateways use address 1 by default, one gateway per address in part 1; 0.5.x
  nodes need no reconfiguring.
- A gateway skips the 30 s radio-settings check and answers nodes' boot
  report with `ConfigAck` itself.
- The server can update, reboot and set the TX power of a gateway; other
  gateway settings only over Bluetooth.
- The Bluetooth window opens after every start and runs alongside normal
  work.
- The beacon's UTC offset comes from the server in the sync reply.
