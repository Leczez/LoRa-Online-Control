## LoRa Online Control Protocol

The purpose of this protocol is to send the SPORTident punches from a SPORTident device to MEOS using LoRa.


## Protocol Structure
- ~~Packets should have some form of crc or identifier to make sure that the data received is from one of our own nodes and the data is correct.~~ Identifier: done, see "Network Identification" below — now the radio's own sync word, not an application-layer prefix. CRC: LoRa's own hardware CRC (`crc_on` in `sx127x::Config`, on by default on both ends) already covers over-the-air corruption at the driver level — `receive()` drops a CRC-failed packet before the application ever sees it, so no separate payload-level CRC was needed on top.
- ~~Heartbeat data should be sent to make sure that the receiver knows that the node is alive, together with the voltage of the battery of the node if it has one and other status data that could be necessary.~~ Done for battery voltage/percentage, see "Heartbeats" below. Other status data (e.g. SI-master-connected state) isn't carried yet — a natural extension of the same `HB` format if needed later.
- ~~Packets should be as small as possible to maximize range and minimize airtime.~~ Done for the high-frequency frames (PUNCH/PACK/HB), see "Wire Format" below — packed binary instead of decimal text, roughly halving their size. The rare control frames (CMD/ACK/VQUERY/VERSION/CACK) stay plain text on purpose.

## Network Identification

Previously implemented as a plaintext deployment-ID prefix sent on *every*
frame (`--network-id`/`NetworkFilteredRadio`) — removed as part of a wire
protocol efficiency pass, since it cost airtime on every single packet for
something the radio's own hardware can already do for free: the LoRa
**sync word** (`--sync-word`/`LOC_SYNC_WORD` on the base station,
`NodeConfig::sync_word` on esp32-node — see "RF Parameters" below for how
that gets set/verified) is checked by the chip itself during preamble
detection, rejecting a
mismatched packet *before it's even demodulated*, rather than after
receiving and parsing a whole extra prefix.

This is still a **plain-text-equivalent guard against accidental
cross-talk**, not a security mechanism — it protects against another event
running this same open-source firmware nearby, not a deliberate spoofer who
has the source and could easily match it. Every node and base station in
one deployment must use the same sync word value; **change it away from the
default (18/0x12) for a real deployment** — that specific value is a very
commonly used default across LoRa projects generally, not unique to this
one, so leaving it unchanged gives little real protection against a nearby
deployment of *this* firmware (which also defaults to it) let alone other
LoRa gear.

## Wire Format

Two encodings coexist on this protocol, split by traffic volume:

- **PUNCH, PACK (punch ack), and HB are packed binary.** These are the
  frames sent continuously for the life of an event — a heartbeat every
  `--heartbeat-interval` forever, a punch (and its ack) for every real
  event. Airtime here compounds across the whole competition, so every byte
  matters. A leading tag byte (`0x01`=PUNCH, `0x02`=PACK, `0x03`=HB —
  chosen to never collide with a text frame below, which all start with an
  ASCII uppercase letter, 0x41+) identifies the frame; every other field is
  a fixed-width big-endian integer, not decimal text.

  | Frame | Layout | Size |
  |---|---|---|
  | PUNCH | `[tag:1][origin:u16][dest:u16][card_id:u32][count:u8]{[station:u8][time_s:u32]}×count` | 10 + 5×count bytes |
  | PACK | `[tag:1][node:u16][card_id:u32]` | 7 bytes, fixed |
  | HB | `[tag:1][flags:1][battery_pct:u8][battery_mv:u16]` + fields (see Heartbeats) | 5 bytes + fields |
  | BEACON | `[tag:1][unix_s:u32][utc_offset:i8, 15-minute units]` (tag `0x04`) | 6 bytes, fixed |

  HB's `flags` byte: bit 0 = battery fields are meaningful (both zeroed
  otherwise), bit 1 = the sender said anything at all about SI-master
  presence, bit 2 (only meaningful if bit 1 is set) = that presence itself.
  One fixed shape covers every sender — a mains-powered relay with no
  battery/SI concept just zeroes those bits, rather than needing the three
  different text shapes this format used to have.

  A ~30-byte, 2-punch PUNCH frame that took 34 bytes as text now takes 20;
  a typical HB drops from 12 bytes to 5; a PACK drops from 15 to 7.

- **CMD, ACK, VQUERY, VERSION, and CACK stay plain ASCII text**
  (`loc-server/src/protocol.rs`'s `Frame` enum). Each of these is sent at
  most a handful of times per node per session — a boot announcement, an
  occasional settings change — so the airtime cost of decimal-text framing
  is negligible in aggregate, and staying human-readable in `lora-tui`'s
  raw traffic log or a serial console is worth more than the few bytes
  binary framing would save here.

**Dispatch order matters.** A receiver must check for the three binary tags
*before* attempting any UTF-8 decode of a payload — `String::from_utf8_lossy`
silently substitutes invalid byte sequences rather than failing, which would
corrupt a genuinely binary PUNCH/PACK/HB payload instead of just failing to
match it. Both `loc-server` (`backend.rs`'s receive loop) and `esp32-node`
(`main.rs`'s receive loop) check the binary shapes first and only fall back
to text for whatever's left.

**Logging stays fully readable despite the wire bytes not being.** Every
log line — journal output, and the Radio page's/`lora-tui`'s traffic log alike —
shows a decoded human-readable description (`describe_payload` in
`backend.rs`) rather than the raw bytes, so this efficiency pass costs
nothing in field debuggability; only the actual over-the-air bytes shrank.

## Addressing

The LoRa node address and the SPORTident control/station number are two
separate things, not one:

- **LoRa node address** — a small integer, unique per physical device,
  assigned at commissioning (or derived from the device's hardware chip ID).
  Used for addressing on the radio link itself: which node a command packet
  targets, which node's traffic the base station is looking at.
- **SI station/control number** — the control code the SI unit is
  programmed with. Carried as payload data (punches already encode which
  station a punch belongs to; heartbeats should too), never as the LoRa
  address.

This split matters for a real deployment pattern: some controls run two
independent SI masters programmed with the *same* control number for
redundancy (e.g. a remote or high-traffic control). If the LoRa address
were tied to the station number, both nodes would collide on one address
and the base station could never single one out for a command. With the
split, both nodes get distinct LoRa addresses and both report the same
station number in their payloads — the base station sees "node 5 → control
31 (primary)" and "node 6 → control 31 (backup)" as clearly separate.

Including each node's hardware chip ID in heartbeats and a commissioning/
join packet (rather than on every packet, to save airtime) lets the base
station detect a genuinely dangerous failure mode: two nodes accidentally
sharing a LoRa address, which would otherwise be silently ambiguous.

## Punch Delivery

Every punch a SportIdent master hands a node is buffered to disk immediately,
unconditionally — independent of whether or when it can actually be
transmitted. Delivery over the radio link itself works as **stop-and-wait**:

- A node holds at most **one punch outstanding** at a time. It doesn't
  attempt the next buffered punch until the current one is acknowledged.
- **LoRa is a broadcast medium — every node in radio range decodes every
  packet, regardless of what `dest` its sender used.** Nothing at the radio
  layer filters by destination (see `sx127x::Sx127xSpi::send`, whose own
  `dest` argument is unused — purely the caller's bookkeeping). So `PUNCH`
  carries its intended final destination explicitly in the payload itself
  (see "Wire Format" above for the exact binary layout) and every node that
  overhears it checks `dest == own_addr` before reacting: only the
  addressed node buffers and acks it. A non-addressed, non-relay node still
  logs it — decoded back to a readable description, not the raw wire bytes
  — in `lora-tui`'s packet log or the Radio page, full visibility into
  everything overheard, it just doesn't buffer or ack. A relay forwards the
  raw bytes unchanged, so `dest` stays the true final destination through
  every hop rather than needing to be rewritten per-hop. (`Frame::Command`/
  `Frame::Ack` and the binary `PACK` frame already carried an explicit
  `target`/`node` field checked the same way — `PUNCH` was the one payload
  type missing this until now.)
- The receiver (whoever gets a `PUNCH` payload) buffers it on its own end,
  then sends back a binary `PACK` frame naming the sending node and the
  card involved (see "Wire Format" above) — so that on a shared channel
  with multiple nodes, only the node actually waiting for that ack acts on
  it.
- If no ack arrives within a retry window, the node resends the exact same
  payload and keeps waiting — **there's no give-up count for punches**,
  unlike the bounded retry used for command packets below. A punch is real
  event data, not a settings tweak; it's held and retried indefinitely
  rather than ever silently dropped.
- The ack itself is sent best-effort, not separately retried — if it's lost,
  the sender's own retry timeout resends the punch, which prompts another
  ack attempt. This is self-healing without needing the ack path itself to
  be reliable.
- Since only one card_id is ever outstanding per node at a time, the ack
  only needs to name it — no separate sequence number was needed on top of
  what `PUNCH` already carries.

## LoRa Online Control server (the base station program)

Since 0.5.0 one program, `loc-server` (one container,
`compose/loc-server.yml`), does what lora-server, roc-server and
the competition monitor (`dashboard`) did as three: it stores every punch
where MeOS reads it and serves the pages. Since 0.6.0 it has no radio of
its own: LoRa reaches it through gateways (next section), so it runs on any
machine. Design:
`docs/superpowers/specs/2026-12-09-merge-into-lora-online-control-design.md`.
It is a base station only — no field-node or relay role (see "Relay Nodes").

**Punches.** A punch relayed by a gateway, or a test punch, is stored in the
one SQLite database (`LOC_DB`, default `/var/lib/loc-server/loc.db`) under
the current competition ID, and only then confirmed to its gateway — which
had already acked the node (see "LoRa Gateways"). There is no push queue any more, and no duplicate
filtering (a punch resent after a lost ack reaches MeOS twice, as before).

### Web server

One HTTP server on `LOC_LISTEN` (default `0.0.0.0:8080`, the port MeOS used
for roc-server) and, while nodes or a `lora-tui` from 0.4.x are around, the
same on `LOC_LEGACY_LISTEN` (default `0.0.0.0:8082`; empty = off; a busy
port is logged, not fatal). It is the pages, the API and `lora-tui`'s *only*
transport: `lora-tui` is a plain HTTP client (`--server-url` /
`LOC_SERVER_URL`, default `http://127.0.0.1:8080`), so it can attach from
another machine.

Pages: `/` Radio, `/meos` MeOS, `/monitor` Monitor (each links the other
two). `GET /health` → 200 `ok`.

- `GET /status.json` — the base's `own_addr`, `version`, `competition_id`,
  `radio_ready`, the per-node table, the recent packet log, `meos` (below)
  and `problems` (the Monitor's warnings, below). Each log line carries a
  monotonically increasing `seq` (never reused, even once the line ages out
  of the bounded history) so a polling client can tell "new since last poll"
  apart from "same line, fresher age". `lora-tui`'s `HttpRadio`
  (`backend.rs`) polls this every 500 ms and feeds newer lines through
  `parse_rx_line`/`parse_status_line`. Also: each node's
  `last_heard_secs_ago` and `last_rssi`, `started_secs_ago`,
  `heartbeat_interval_secs`, `expected_nodes`, `test_card_id`,
  `node_test_punches` (`commanded` → `acked` → `received`, or `failed`),
  `base_tx_power_dbm`, `base_time`, `base_temp_c` and `firmware`. 0.5.0
  removed `roc_reachable`, `push` and `dashboard_url`.
- `meos` — what MeOS reads: `competition_id`, `meos` (last accepted poll:
  age, protocol, lastId; last rejected poll: age and the competition ID it
  carried), `store` (`latest_id`, `unfetched` — null until MeOS has polled
  since start — and the oldest unfetched age), `recent_punches` (last 30,
  each `fetched` once MeOS has polled past its id), `sources` (punches per
  node) and `competitions` (every competition ID with stored punches:
  `competition_id`, `punches`, `first_received`, `last_received` as
  ISO-8601 UTC, newest activity first).
- `GET /roc` (`unitId` = competition ID, `lastId`) and `GET /mip`
  (`competition` header, `LastId` header or `lastid`) — what MeOS's Online
  Input polls, unchanged from roc-server: punches of the current competition
  after the given id; 403 for another competition ID. Punch ids are
  AUTOINCREMENT, never reused.
- `POST /setcompetitionid` (form `competition_id`) — saved, so a restart
  keeps it; `LOC_COMPETITION_ID` only applies until one is saved.
- `POST /clearcompetition` (form `competition_id`, `confirm`) — deletes one
  competition's punches when `confirm` repeats the ID exactly (400
  otherwise), answers `{"deleted": n}`.
- `POST /testpunch` (form: `card_id`, `station`, and `time_s` or `time` as
  `HH:MM[:SS]`) — stores a punch tagged `source="test"`, without the radio.
- `POST /nodetestpunch` (form: `addr`, optional `station`, default = `addr`)
  — asks that node to send a test punch over LoRa (the `TestPunch` command,
  see "Command Packets"), using the configured test card and the current
  local time. 400 `set a test card number first` when none is set.
- `POST /setexpectednodes` (form: `expected_nodes`, e.g. `10, 11, 12`;
  empty turns it off) and `POST /settestcard` (form: `test_card_id`; empty
  clears it) — saved, so they survive a restart; `LOC_EXPECTED_NODES` /
  `LOC_TEST_CARD_ID` only seed them. Answer 303 back to `/`, or 400 naming
  the bad value.
- `POST /send` (raw text body) and `POST /sendbin` (hex body) — `lora-tui`'s
  raw sends, to the address set with `POST /setdest` (form `dest`; broadcast
  until set). A debugging tool, not routing.
- `POST /cmd` (form: `target`, `heartbeat_interval_secs`) and
  `POST /setcfg` (form: `target`, `setting` — the `key=value` text
  `Setting::encode()` produces, e.g. `sf=11`) — originate a Command Packet
  (see below) to `target`, with the usual retry/ack bookkeeping.
- `/askconfig`, `/askstatus`, `/ping`, `/reboot`, `/update`, `/settime`,
  `/setbasepower` and `/firmware/…` — see their sections below.

The command endpoints feed the daemon's internal command channel, read by
the same `run_daemon_loop` dispatch whichever endpoint (or `lora-tui`) sent
the command.

### Competition monitor

The `/monitor` page. `GET /api/status` returns `{version, lora, roc,
problems, fetched_at}` — `lora` is `/status.json`, `roc` its `meos` part
(the shape the separate dashboard service served). `problems`:
`{level: "warn"|"alarm", key, message}`, alarms first; keys `node:<addr>`,
`radio`, `meos:poll`, `meos:rejected`, `meos:unfetched` (from
`monitor-rules`, shared with `lora-tui`). Limits: `LOC_MONITOR_*` settings.
The page's actions: `POST /api/competition` (form `competition_id`; answers
`{"lora": null, "roc": null}` when saved), `POST /api/settime`,
`POST /api/competitions/clear` and `POST /nodetestpunch`.

### Settings and upgrading to 0.5.0

Every setting is a `LOC_*` environment variable, read from
`/etc/loc-server/env` (`scripts/deploy.py` writes and validates
it). During 0.5.x the 0.4.x names still work when the `LOC_` one is unset,
each with a warning at start-up (`legacy_env.rs`): `LORA_X` → `LOC_X`,
`ROC_SERVER_COMPETITION_ID` → `LOC_COMPETITION_ID` (it wins over
`LORA_COMPETITION_ID`), `ROC_SERVER_LISTEN` → `LOC_LISTEN`,
`LORA_WEB_LISTEN` → `LOC_LEGACY_LISTEN`, `DASHBOARD_X` → `LOC_MONITOR_X`.
Removed: `LORA_PUSH_TO`, `LORA_PUSH_INTERVAL_SECS`, `LORA_ROC_HEALTH_URL`,
`LORA_HEALTH_LISTEN`, `LORA_HEALTH_CHECK_INTERVAL_SECS`,
`LORA_DASHBOARD_URL`, `LORA_RELAY`, `LORA_DEST`, `ROC_SERVER_LORA_HEALTH_URL`,
`ROC_SERVER_DASHBOARD_URL`, `ROC_SERVER_HEALTH_CHECK_INTERVAL_SECS`,
`DASHBOARD_LISTEN`, `DASHBOARD_LORA_URL`, `DASHBOARD_ROC_URL` and the
dashboard's push limits.

**Upgrading a 0.4.x base station** is `scripts/deploy.py all
lora-base-station`, nothing by hand:

- it builds `/etc/loc-server/env` from the three old env files
  (kept), and refuses a setup whose services ran on different machines;
- once the new image is built it removes the old `lora-server`,
  `roc-server` and `dashboard` containers (their volumes stay);
- on its first start the program imports roc-server's punches with their
  ids (MeOS keeps its place), lora-server's punches that never reached
  roc-server (under roc-server's competition ID) and the saved settings
  (`import.rs`; the old databases are mounted read-only and left as they
  are). If that import fails the program doesn't start, and says why. A
  0.4.x database it can't find is logged ("no 0.4.x database at …") and
  shown by deploy.py: the import runs only on the very first start;
- the node firmware 0.4.x published (`/var/lib/lora-server/firmware`) moves
  to `/var/lib/loc-server/firmware`, so nodes can update at once.

**Going back to 0.4.x** if the new program won't start: `ssh
lora-base-station sudo podman rm -f loc-server` (frees the radio
and the ports), check out the commit that was deployed before and run its
`scripts/deploy.py all lora-base-station`. The 0.4.x env files, volumes and
databases are left as they were. Punches received since the upgrade are only
in `/var/lib/loc-server/loc.db`; delete that file before upgrading
again, or the import is skipped (it only runs while the file doesn't exist).
deploy.py prints these steps when the start fails.

MeOS keeps polling `http://<base>:8080/roc` (or `/mip`) — unchanged on a Pi.
Nodes already in the field fetch firmware updates from `:8082`, which stays
served; new node builds use `:8080`. Turn `LOC_LEGACY_LISTEN` off only once
every node runs 0.5.x firmware. The pages move from :8082 (lora-server) and
:8090 (monitor) to :8080.

## LoRa Gateways

Design: `docs/superpowers/specs/2026-12-09-esp32-lora-gateway-design.md`.
Since 0.6.0 the server hears LoRa only through **gateways**: an ESP32
device in the `gateway` role (same firmware as the nodes) or `loc-gateway`,
a Raspberry Pi with its wired RFM96. Both run the same logic
(`loc-gateway-core`).

**Address.** A gateway has a LoRa address, default **1** — what deployed
nodes already send to (`dest`). In 0.6.0 run **one gateway per address**
(the Pi or an ESP32, not both: both would ack and relay the same frames);
several gateways at once come later.

**What a gateway does on air.** A PUNCH addressed to it is put in its
queue (in PSRAM on the ESP32, up to 2000 punches, **lost if the gateway
loses power before the server confirms them**; one SQLite row per punch on
the Pi, which survives a power cut), then
**acked by the gateway** (PACK) — a resend after a lost ack is acked again
and kept once. When its queue is full it doesn't ack (the node keeps the
punch and resends). A node's boot report `VERSION` is answered with `CACK`
by the gateway itself (it skips the nodes' 30 s radio-settings check). It
sends the beacon (next-but-one section) and transmits what the server asks.
Everything else it hears (heartbeats, replies, other punches) is relayed.

**Sync** (`loc_gateway_core::sync`): once a second the gateway sends
`POST /gateway/sync` to the server (header `X-Gateway-Key` = the server's
`LOC_GATEWAY_KEY`; 401 otherwise), JSON:

- request: `gateway` (its address), `version`, `battery_pct`, `punches`
  (unconfirmed, oldest first: `seq`, `src`, `rssi`, `age_ms`, `hex` of the
  frame), `frames` (the rest: `src`, `rssi`, `age_ms`, `hex`), `last_command`;
- reply: `stored` (punch seqs the server has stored — the gateway deletes
  them), `commands` (`id`, `dest`, `hex`: transmit in order, once),
  `gateway` (`{"cmd":"update","force":…}`, `{"cmd":"reboot"}`,
  `{"cmd":"tx_power","dbm":…}`), `unix_ms`, `utc_offset_s` (beacon time
  zone, and its clock when the gateway has none).
  `epoch` identifies the server start (the gateway sends back the last one
  it saw): command ids restart at 1 after a server restart, so a new epoch
  makes the gateway forget its old `last_command`; a gateway that has just
  started (no epoch yet) begins after `latest_command` instead of repeating
  the last minute's commands. Both fields are optional on the wire.

The server feeds relayed frames through the same handling its radio used
to, so node health, replies and the Monitor work as before; it waits up to
0.5 s for a sync's punches to be stored so the reply confirms them. A seq
it already stored is confirmed again without storing it twice; an
unreadable punch is confirmed and dropped (logged). The server sends no
PACK/CACK on air; its commands go to every gateway synced in the last 30 s.
While the server is unreachable a gateway keeps punches (never dropped; an ESP32 loses them only if it loses power) and
other frames (bounded: 200 / 10 min), and backs off (1, 5, 10, 30 s) since a
failed sync blocks its radio loop for its timeout.

**On the server's pages**: a card per gateway (last sync, battery, punches
waiting, version) with Update (ESP32: installs the published image over its
Wi-Fi; the Pi is updated by deploy.py) and Restart (`POST /gatewayupdate`,
`/gatewayreboot`, form `id`); `gateways` in `/status.json`; the Monitor
warns when a gateway hasn't synced for 30 s (alarm at 120 s) and alarms
"No LoRa gateway connected". `/setbasepower` sets the gateways' TX power.

**Pi gateway** (`loc-gateway`, container `compose/loc-gateway.yml`):
settings in `/etc/loc-gateway/env` — `LOC_GW_ADDR` (1),
`LOC_GW_SERVER_URL` (`http://127.0.0.1:8080`), `LOC_GW_KEY`, and the radio:
`LOC_GW_RESET_PIN`, `LOC_GW_DIO0_PIN`, `LOC_GW_FREQ`, `LOC_GW_SF`,
`LOC_GW_BW_HZ`, `LOC_GW_CR`, `LOC_GW_SYNC_WORD`, `LOC_GW_POWER`,
`LOC_GW_BEACON_INTERVAL`, `LOC_GW_QUEUE_CAPACITY`. Clock from the Pi's NTP.

**ESP32 gateway**: set up over Bluetooth (below); keeps Wi-Fi up (its two
networks), syncs with `local_url` + `gateway_key` or `vps_url` + `vps_key`
(the VPS relay comes later), clock from SNTP (the server's until then).
OLED: `GW 1`, battery, `WiFi ok`, `Srv ok`, `Queue 3`.

### Bluetooth setup

Every ESP32 device, node or gateway, opens Bluetooth LE for **120 s after
every start**, while working normally, advertising `LOC <role> <number>`;
no PIN; the OLED counts down (`BT setup 1:45`). Service
`6e1a0001-5d2b-4c8e-9b3a-7f4e2c1d0a00`: characteristic `…0a01` — read the
settings JSON (secrets as `•••`, plus `version`), write new settings as
JSON in chunks of ≤ 180 bytes then `{"save":true}`; characteristic `…0a02`
notifies `ok` (saved, the device restarts) or a JSON array of errors.
Settings: `role` (node|gateway), `addr`, `dest`, `server_mode`
(local|vps), `local_url`, `vps_url`, `vps_key`, `gateway_key`, `wifi` (≤ 2
networks), `radio` (`freq_hz`, `sf`, `bw_hz`, `cr`, `sync_word`,
`tx_power_dbm`). The page: `setup-page/` (Chrome on Android, served over
HTTPS); how-to: `docs/devices/esp32-s3/setup-and-gateway.md`. Replaces the
Wi-Fi setup portal.

### Upgrading to 0.6.0

`scripts/deploy.py all lora-base-station` deploys the server and the Pi
gateway together: the radio settings in `/etc/loc-server/env` move to
`/etc/loc-gateway/env` (`LOC_SF` → `LOC_GW_SF`, … — shown in the diff), a
shared gateway key is generated into both, the server container loses its
device access and the gateway's gets it. Nodes in the field need nothing:
the gateway uses address 1 and speaks the same LoRa protocol. Removed from
the server: its radio, SI reader and beacon, the radio settings
(`LOC_RESET_PIN`, `LOC_DIO0_PIN`, `LOC_SF`, `LOC_BW_HZ`, `LOC_CR`,
`LOC_SYNC_WORD`, `LOC_FREQ`, `LOC_POWER`, `LOC_BEACON_INTERVAL`) and
lora-tui's direct-hardware mode.

## The relay (loc-relay)

Design: `docs/superpowers/specs/2026-12-10-loc-relay-design.md`; how to set it
up: `docs/relay.md`. For a remote gateway (an ESP32 on 4G in the forest) that
can't reach a server behind a router: a small program on a VPS, `loc-relay`,
sits between the gateways and the local server. It stores and forwards; it has
no pages and no node logic. Every node and gateway still shows up on the local
server.

**The competition ID is the key and the namespace.** A gateway in internet
mode sends `POST /gateway/sync` (unchanged, `loc_gateway_core::sync`) to
`https://<relay>` with `X-Gateway-Key: <competition ID>`; the relay keeps
punches, commands and gateway health separately per ID. A valid ID is 1–64
characters of `A-Za-z0-9._-` and `åäöÅÄÖ` (precomposed; no spaces; anything
else: 401). Because a header is ASCII, the ID is sent percent-encoded
(`Vårcupen` → `V%C3%A5rcupen`; plain ASCII IDs are unchanged) and the relay
decodes it; `loc_gateway_core::relay::{encode_key, decode_key,
valid_competition_id}` are the one rule and encoding. **Any ID is accepted** —
there is no registry. The ID is also the password: whoever knows it can sync,
pull and clear that ID, so use a long unguessable one for events that matter
(`spring-cup-7f3a91c2e4b8`, not `spring-cup`). The relay never lists IDs.

**Gateway side.** The relay saves a sync's punches (SQLite, WAL, full sync, one
transaction) before the reply confirms them (`stored`), so a gateway deletes a
punch only once it is durable on the relay; a resend after a lost reply is
confirmed again and stored once. Over a cap (below) it neither saves nor
confirms. The rest of the reply (`commands`, `gateway`, `epoch`,
`latest_command`, clock) is what the local server left for that gateway.

**Local server side.** With `LOC_RELAY_URL` set, `loc-server` pulls once a
second: `POST /relay/pull` with `X-Gateway-Key` = its **current competition ID**
(switching the ID on the page changes which space it pulls; remote gateways
must be set to the new ID over Bluetooth). Body (`loc_gateway_core::relay`):
`confirm_punches`, `confirm_frames` (item numbers the server has stored/handled
— only then does the relay delete them) and `outbox` (per gateway: `commands`,
`gateway_cmds`, `epoch`, `latest_command`, clock — the `GatewayHub`'s reply).
The reply lists, per gateway, its latest sync (`version`, `battery_pct`,
`queued`, `last_command`, `epoch`, `fresh` = synced since the last pull) and
up to 200 unconfirmed punches plus undelivered frames. The server feeds each
through the same `GatewayHub::sync_trusted`, so node handling, health,
confirmations and command ids are the ones of a local gateway; a gateway that
stops syncing keeps ageing on the Gateways card (marked "Via relay") and trips
the Monitor rule. A relay punch pulled twice (the server crashed before
confirming) is stored once (the hub's seq state).

**Epochs.** Command ids restart at 1 when the server restarts, so every reply
carries a server `epoch`. Until the local server has pushed its own, the relay
answers with its own epoch, which lives above 2^62 (a server's is milliseconds
at start): the relay never passes its own epoch on to the hub as if it were the
server's. A command takes about one pull plus one sync (≈ 2–3 s) to reach a
gateway; the first contact needs a few rounds for the epoch handshake.

**Clearing.** `GET /clear` is a page (type an ID, see stored / not-yet-fetched
punches and the gateways' last sync, type it again, Clear); `POST /clear` and
`GET /clear/status` take the ID in `X-Gateway-Key`. The local server's page has
a **Clear relay punches** button (`POST /relayclear`). No admin key.

**Limits** (a public relay can't be filled): 20 000 stored punches per ID,
200 000 in total, 1000 IDs, 64 gateways per ID, 1000 buffered frames per ID
(10 min), request bodies ≤ 256 KB, 200 punches per pull. A sync must look like a
real gateway's (400 otherwise): punches and frames are hex of at most 255
bytes, at most 100 punches and 200 frames, a version of at most 32 characters.
A pull can't create state: an outbox is kept only for a gateway that has
synced under that ID, capped at 100 commands and 16 gateway-only commands.
**Retention:** punches nobody fetched for 30 days are dropped, and IDs with
nothing stored and no sync for 30 days are forgotten (so junk IDs free
themselves; the relay logs a warning when it is at its ID limit). A new ID
beyond the limit looks like a wrong key (401). The local server and the
gateways' setup refuse a competition ID the relay would refuse (the page shows
why when the relay link has a problem).
Gateway health, frames and queued commands are in memory (lost on a relay
restart, rebuilt by the next syncs); only punches are in SQLite. Measured
(release build): ~21 000 punches/s saved in batches of 50, ~36 000 pull
lookups/s on 100 000 rows. All SQL uses bound parameters.

**Settings.** Relay (`/etc/loc-relay/env`): `LOC_RELAY_DOMAIN` (Caddy's
certificate), `LOC_RELAY_LISTEN` (default `0.0.0.0:8081`), `LOC_RELAY_DB`
(default `/var/lib/loc-relay/relay.db`). Local server: `LOC_RELAY_URL` (empty =
no relay). Gateways: server mode "Internet", the relay's address and the
competition ID, over Bluetooth. **Deploy order:** the relay first
(`scripts/deploy.py loc-relay <vps>`), then the local server with
`LOC_RELAY_URL`. An internet-mode gateway still downloads firmware updates
from its `local_url` (not from the relay).

## Heartbeats

**Heartbeat format (binary, tag `0x03`).** Five base bytes `[0x03][flags]
[battery %][battery mV, big-endian]` (flags: `0x01` battery valid, `0x02` SI
status known, `0x04` SI master connected), then any number of **fields**,
each `[type << 4 | length][value…]` — the header byte carries the field's
type (top 4 bits) and its value's length in bytes (bottom 4, 0–15). Type 15
is an escape: the real type is the next byte. Defined types: `1` chip
temperature, `2` battery temperature (each one signed byte, °C), `3` SI
master clock offset (i16 seconds, big-endian, clamped to ±32767: how far the
connected master's clock is ahead of the node's beacon-synced clock; sent
only while measured — see "SI Master Clock"). A field whose value is unknown
is simply not sent.

A receiver skips any field type it doesn't know by its length, ignores a
known type with an unexpected length, and drops a field cut off by the end of
the packet — so new fields can be added without updating every base station,
and no total length is needed in the payload (LoRa's explicit header already
carries it, and the radio's CRC rejects corrupted packets). Cost: one header
byte per field; a heartbeat with both temperatures is 9 bytes, the same
airtime at SF11 as 7. **Deploy order:** lora-server versions before this
change accept exactly 5 bytes, so update the base station before flashing
nodes that send fields.

Uplink, `HB` — plain and untracked, no ack, no retry, just a liveness
signal. Binary now (see "Wire Format" above) — one fixed 5-byte shape
covers every sender via its `flags` byte, replacing what used to be three
separate text shapes:

- No battery, no SI-master status (`flags` bits 0 and 1 both clear) — what
  `loc-server` itself sends (a relay has neither concept), and older
  firmware.
- Battery only (`flags` bit 0 set, bit 1 clear) — a shape nothing currently
  emits, kept possible by the format without needing a distinct encoding.
- Battery and SI-master status (all relevant `flags` bits set) — what ESP32
  punch nodes actually send (`esp32-node/src/main.rs`), or just SI-master
  status with no battery reading if the read failed that cycle. SI-master
  presence is reported independently of battery data — whether or not one
  is known doesn't affect whether the other is.

Heartbeats and SI-master connectivity are sent from the node's radio/main
thread, entirely independent of whether an SI master is actually plugged in
(SI reading runs on its own thread — see `spawn_si_reader_thread` in
`esp32-node/src/main.rs`): a node with a dead or unplugged reader but a
healthy radio still shows up as alive, just flagged as having no reader,
rather than going silent and looking indistinguishable from a dead node.

**Heartbeats don't carry an origin field, so they can't relay** (same
limitation as noted under Relay Nodes below).

## Command Packets

The base station needs a way to change settings on a deployed node without
physically hiking back out to it. This is a new **downlink** direction —
everything else in this protocol is uplink (node → base station) —
addressed to one node's LoRa address at a time, matching the addressing
scheme above.

- **Half-duplex constraint.** These radios can't transmit and receive
  simultaneously, so a node can't be commanded mid-transmit. A node opens a
  short listen window after each uplink send (heartbeat or punch) to check
  for a pending command before returning to its normal receive/sleep cycle.
- **Acknowledge confirms applied.** The base station doesn't consider a
  command delivered until the node acks it; LoRa drops packets, so a
  command with no ack gets retried, not assumed to have landed.
- **Two tiers, split by whether a bad value can strand the node.**
  `HeartbeatIntervalSecs`/`TxPowerDbm` apply immediately, any time — worst
  case is a weaker signal or a noisier log, not a lost link. A
  `TxPowerDbm` change is also saved to the node's NVS (clamped to
  2-20dBm), so extra power raised in the field survives a reboot;
  `HeartbeatIntervalSecs` is not saved and resets on reboot. `TestPunch`
  (`testpunch=<card>/<station>/<time_s>`, time in seconds since local
  midnight) is in this same apply-immediately tier: the node acks it and
  queues a one-punch card readout that is sent through the normal PUNCH/PACK
  path like a real card, so it proves the whole chain to MeOS. The commander
  resends until acked, so the node ignores an identical repeat (same card,
  station and time) and just re-acks it. Everything
  that affects reachability itself — `Addr`/`Dest`/`FreqHz`/`SyncWord`/
  `Sf`/`BwHz`/`Cr` — only applies inside a **settings-mode session**:
    - The base station sends `Setting::SettingsMode(true)` to a target
      node. The node acks and starts staging changes into an in-memory
      working copy — the *live* radio config is untouched, so an
      in-progress session can never itself break the ongoing command
      exchange, even when the field being staged is the sync word or SF.
    - Any number of `Setting::Addr`/`Dest`/`FreqHz`/`SyncWord`/`Sf`/`BwHz`/
      `Cr` commands stage into that working copy, each acked individually.
      A field outside its valid range (SF outside 7-12, an unsupported
      bandwidth/coding-rate value) or sent while not in settings mode gets
      no ack at all — the same "no ack, retry or investigate" signal as
      any other dropped command, not a distinct error frame.
    - `Setting::SettingsMode(false)` saves the staged config to NVS, acks,
      then **reboots the node** — there is no "apply without rebooting"
      path, since a NodeConfig is loaded once, at boot, before the radio is
      configured. This isn't a wrinkle to route around, though: it's what
      makes the whole feature safe, because rebooting runs the new config
      straight into the existing post-boot ack-verification window (see
      "RF Parameters" below) — a bad value self-reverts after one
      30-second boot instead of stranding the node the way an unrecoverable
      remote change used to. This is why RF/addressing settings are safe to
      expose over LoRa at all now, when they weren't before that mechanism
      existed.
  `lora-tui`'s `/settingsmode <addr> on|off` and `/setcfg <addr> <key>=<val>`
  (or the web dashboard's equivalents, `POST /setcfg`) drive this from the
  base station side.

## Node Queries, Ping and Reboot

Operator-driven requests from a base station to one node (never periodic —
each costs airtime against the 10% duty cycle). All text frames with the
target or path in the payload; a node without the firmware for them simply
doesn't answer.

| Purpose | Request | Reply |
|---|---|---|
| Ask config | `CFGQUERY <target>` | `CFG <origin> addr=<a> dest=<d> freq_hz=<f> sf=<n> bw_hz=<b> cr=<c> sync_word=<s> tx_power_dbm=<p> hb_interval=<secs> board=<n>` (live values, the first nine keys required; `board` = 1 prototype, 2 pcb-v1 — numeric because loc-server ≤ 0.3.0 drops a `CFG` with any non-integer value) |
| Ask status | `STATQUERY <target>` | `STAT <origin> bat=<pct>/<mv>\|- si=<0\|1\|-> queue=<n> uptime=<secs>` (`queue` = punches the node still holds; counts as a heartbeat) |
| Ping | `PING <seq> <path> <rssis>` | `PONG <seq> <path> <rssis>` |
| Reboot | `CMD <target> <commander> reboot=1` | `ACK …`, then the node restarts |

**Ping / route ping.** `path` is the whole route, originator first, target
last, comma-separated, 2–5 entries (at most 4 hops; no station twice in a
row). `rssis` collects the RSSI (dBm) each hop received the packet at, `?`
for a hop whose radio gave no reading, `-` while empty. A station acts on a
`PING` only where it appears in `path` right after the radio-layer sender,
and on a `PONG` only right before it — everything overheard is ignored, so a
ping can't multiply. It appends its RSSI and passes the packet on; the target
answers with a `PONG` back along the path, which keeps collecting RSSIs. The
originator matches `seq` and gets one reading per hop each way plus the
round-trip time; it gives up after 4 s per hop each way. Forwarding isn't
retried — the operator pings again. Nodes and loc-server (relay or not) all
forward and answer pings; this is independent of `--relay`, so links can be
tested before any relay is configured.

**Reboot** uses the normal command retry path, in the apply-immediately tier.
The node acks, then restarts. Because the restart can beat the ack, the
commander also treats the node's boot `VERSION` announcement as confirmation
and stops retrying — otherwise a retry would reboot it a second time.

The web API for these: `POST /askconfig` (`addr`), `POST /askstatus`
(`addr`), `POST /ping` (`path`: the stations after loc-server, e.g. `12` or
`10,12`), `POST /reboot` (`addr`). Answers appear in `/status.json` per node:
`config {secs_ago, fields}`, `status {secs_ago, queue, uptime_s}`,
`pings [{path, state: pending|answered|no_answer, rssis, rtt_ms, secs_ago}]`
(latest per path), `reboot {state: requested|acked|rebooted|no_answer,
secs_ago}`. lora-tui uses the same routes (`/askconfig`, `/askstatus`,
`/ping <addr> [via <a,b>]`, `/reboot`, and the c/s/p/r keys).

## Firmware Updates over Wi-Fi

A node can update its own firmware over the home Wi-Fi when told to over
LoRa. The radio only carries the trigger and short progress reports; the
image (~0.7 MB) comes over HTTP from loc-server. LoRa can't carry it:
≈540 bit/s at SF11 plus the 10 % duty cycle would take 60+ hours per node.
Design: `docs/superpowers/specs/2026-12-05-ota-updates-design.md`; how-to:
`docs/devices/esp32-s3/ota-updates.md`.

| Purpose | Frame |
|---|---|
| Trigger (base → node) | `CMD <target> <commander> update=1` or `update=force` (also when not newer) |
| Progress (node → base) | `OTA <origin> checking` · `OTA <origin> uptodate <version>` · `OTA <origin> downloading <version>` · `OTA <origin> failed <reason>` |

`update=` is in the apply-immediately tier and uses the normal command retry
path. The node acks, then — unless it refuses — runs the update in the
background while it keeps handling punches and the radio:

1. Join Wi-Fi (network details compiled into the firmware), send `checking`.
2. `GET <base>/firmware/esp32-node-<board>` (its own board: `proto` or
   `pcb-v1`) → one line `<version> <size> <sha256> <board>`. A line for
   another board → `failed verify`. Not newer by SemVer precedence (build
   metadata ignored) and not forced → `uptodate <server version>`.
3. Send `downloading <version>`, stream `GET <base>/firmware/esp32-node-<board>.bin`
   into the spare app slot, check size and SHA-256, mark the slot for boot,
   restart. The boot `VERSION` announcement is the success report.

Failure reasons: `disabled` (built without Wi-Fi details), `busy` (punches
still held or in settings mode — refused even when forced), `wifi`, `server`,
`download`, `verify` (size/SHA-256/image check), `timeout` (3 min cap). Every
failure leaves the running firmware in place and Wi-Fi off. A repeated
`update` while one runs is acked and ignored.

**Rollback.** After an OTA restart the new image must confirm itself (once
the radio is up and the main loop runs); if it crashes first, the bootloader
returns to the previous image, whose `VERSION` then shows the old version.
loc-server reports the outcome per node from the `VERSION` after
`downloading`: the downloaded version → `updated`, another → `rolled_back`;
a `VERSION` while still `acked`/`checking` → `failed` (`restarted`). Like
`VERSION` and `HB`, `OTA` frames are recorded from whoever overhears them and
aren't relayed.

**Compatibility.** No deploy order: a node without OTA firmware doesn't
recognise `update=` and doesn't ack (lora-server shows `no_answer`); an older
lora-server ignores `OTA` frames.

The web API for this: `GET /firmware/esp32-node-<board>` (the
version line) and `GET /firmware/esp32-node-<board>.bin` (the image), from
`esp32-node-<board>.version` / `.bin` in `LOC_FIRMWARE_DIR` (default
`/var/lib/loc-server/firmware`, filled for every board by
`scripts/deploy.py esp32-node <host>`); unknown board, nothing published or
no update in progress → 404. `POST /update` (`addr` = a
node or `all`, optional `force=1`; `all` needs at least one known node).
`/status.json` gains `firmware {"proto": {version} | null, "pcb-v1": …}` and per node
`update {state, detail, target_version, secs_ago}` with `state` one of
`requested acked checking downloading updated uptodate rolled_back failed
no_answer`. lora-tui: `/update <addr|all> [force]` and the `u` key, both with
a y/n confirmation.

loc-server sends `update=` to one node at a time (the next once the previous
one acked, reported progress or gave up) and stops retrying as soon as an
`OTA` frame arrives; a late ack never moves a node's state backwards. The two
firmware routes answer 404 unless some node is updating (requested within
5 min and not finished), because the image contains the home Wi-Fi details.
The node delivers any punches it still holds before it restarts into the new
image, and erases the spare slot before it starts the download.

## Base Station Beacon

Each gateway broadcasts a binary beacon `[0x04][unix_s: u32][utc_offset: i8
in 15-minute units]` (see "Wire Format") every 60 s (`LOC_GW_BEACON_INTERVAL`
on the Pi), in the server's time zone (from the sync), once it has synced
(default 60, 0 = off; 0.99 s on air at SF12 — the same as the text `BEACON
<origin>` it replaced — under 2 % of the base's airtime). It carries the
base's clock and time zone: nodes set their own clock from it (plus its time
on air) and use it for the SI master clock (next section) and to resolve
AM/PM of autosend punches. Logged as `TX 65535 BEACON 2026-12-08 21:04:05
+01:00`. Nodes treat the base as reachable when they heard a beacon — or
any frame from their `dest` — within the last 3 minutes, and record its
RSSI; the pcb-v1 board shows both on its OLED ("Base OK 12s" / "Base lost
5m" / "Base not heard", "Sig -85 dBm"). It is one-way: it tells a node it
*hears* the base, which almost always also means the base hears it.
Answering every node's heartbeat instead would exceed the 10 % duty cycle
with about five nodes at SF12. Older nodes ignore the beacon; a base logs
another base's beacon and otherwise ignores it. Not relayed.

## SI Master Clock

Design: `docs/superpowers/specs/2026-12-08-si-master-clock-sync-design.md`;
how-to: `docs/devices/esp32-s3/si-master-clock.md`.

A master with a weak backup battery comes up with a wrong clock and stamps
wrong punch times. The node **never** changes the master's clock on its own:
it warns, and the operator sets it with a command.

| Direction | Frame |
|---|---|
| base → node | `CMD <target> <commander> siclock=1` (apply-immediately, normal retries) |
| node → base | `ACK …`, then `SICLOCK <origin> ok <offset_s>` / `notsynced` / `nomaster` / `failed` |
| node → base | heartbeat field 3: the master's clock offset (s) |

After acking `siclock=1` the node answers `notsynced` if it hasn't heard a
beacon since boot (it never writes a guess), `nomaster` without a master,
else it sends SI **SET TIME** (`0xF6`, 7 bytes: year % 100, month, day,
`(day_of_week << 1) | pm` with 0 = Sunday, seconds within the 12-hour half
big-endian, 1/256 s) from its local time, reads it back with **GET TIME**
(`0xF7`, reply = 2-byte station code + the 7 bytes) and reports `ok
<offset>` when the master reads back within 2 s, else `failed`. Layout
cross-checked against the `sportident` npm package; not against SportIdent's
manual.

The node measures the offset with GET TIME when a master connects and after
`siclock`, and from every autosend punch (12-hour time, compared modulo 12
h); it doesn't poll. loc-server keeps it per node as `si_clock_offset_s`
and the shared problem rule warns above 120 s: "Node 10: SI master clock off
by +3 h 12 min — send Set SI clock".

loc-server: daemon command `SETTIME <addr|all>` (`all` goes one node at a
time), `POST /settime` (`addr` = node or `all`; 400 for anything else or
`all` with no known nodes), per node `si_clock_set {state, offset_s,
secs_ago}` with `state` one of `requested acked ok notsynced nomaster failed
no_answer`, and top-level `base_time {unix_s, utc_offset_s}` in
`/status.json`. lora-tui: `/settime <addr|all>` and the `k` key (y/n
confirm). Buttons "Set SI clock" / "Set SI clock on all nodes" on the
Radio page and the Monitor (`POST /api/settime`, the same as `/settime`).

**Deploy order:** none needed for the beacon or field 3 (older nodes ignore
the binary beacon, older bases skip field 3 by its length). An older node
doesn't know `siclock=` and doesn't ack it (`no_answer`).

## Version Reporting

Every node and loc-server instance embeds its own build version
(`<semver>+<git-sha>[.dirty]` — see each crate's `version.rs`/`VERSION`
const, and the repo-root `VERSION` file for the semver half). Two ways it
reaches the base station:

- **Boot announcement** — `VERSION <origin> <version>`, unprompted, right
  after the radio comes up. Passive discovery: an operator doesn't have to
  remember to query every node after a redeploy, it just shows up in the
  node table the next time each node reboots. Re-sent every
  `CONFIG_VERIFY_RETRY_INTERVAL` for up to `CONFIG_VERIFY_WINDOW` after
  boot (not just once) — see "RF Parameters"' "Config verification" below,
  since this doubles as that mechanism's own probe.
- **On-demand query** — `VQUERY <target>` (downlink), answered with the
  same `VERSION <origin> <version>` uplink frame. Reachable via
  `lora-tui`'s `/queryversion <target-addr>`, the web dashboard's "Query
  node version" form, or `POST /queryversion` (form field `target`)
  directly.

Both are deliberately simple compared to `Command`/`Ack`:

- **No `commander`/relay-routing field.** Same accepted limitation as `HB`
  (see above) — a `VersionReport` is recorded from whoever overheard it,
  unconditionally, the same way battery/SI-master state already is from any
  overheard `HB`. This is a one-off diagnostic value, not safety-critical
  config, so the complexity of `Command`'s retry-tracked, relay-aware
  exchange isn't worth it here.
- **`loc-server` acks every `VersionReport` it receives with a
  `ConfigAck`** (see "RF Parameters" below), whether that report was a
  `VQUERY` reply or the unprompted boot announcement — it doesn't
  distinguish which prompted it, since either is equally valid proof the
  reporting node's current LoRa mode is reaching the base station. This
  `ConfigAck` isn't itself retried or relayed, and a `VQUERY` reply that
  goes unheard just means re-issuing the query or waiting for the node's
  next boot — only the boot-announcement path (see below) actually retries
  on a missing ack, and only for the 30s config-verification window, not
  indefinitely.
- **`VersionQuery` still relays like `Command`** (`--relay`, forwarding
  toward `target` if not addressed to this node) so a query can still reach
  a node behind a relay — only the *reply* (and `ConfigAck`) skip relay/
  commander routing, same as `HB`.

## Relay Nodes

**Since 0.5.0 nothing implements relaying:** it was a lora-server role
(`--relay`, `--dest`), and the merged base-station program dropped it.
What follows is the design the wire format still supports (origin and
commander travel in the payload), kept for a future ESP32 node relay mode.

A control point out of direct range of the base station can reach it via a
relay — another node (either a dedicated relay-only device, or a normal
control-point node doing double duty) that forwards its traffic on. The
topology for an event is known at setup time, so relay paths are **fixed
and configured at commissioning**, not discovered dynamically — no route
discovery, no loop-avoidance protocol, just "node 7 relays via node 5."
This keeps a relay node's logic small: it either has traffic of its own to
send, or a packet arrives that isn't addressed to it but matches its
configured forwarding rule, and it re-transmits that packet on its own next
uplink turn.

- **Origin/commander address travels in the payload, not just the radio
  header — implemented for punches and commands.** The radio-layer address
  on each hop is only the *next hop*, so after one or more relay hops
  `pkt.src_addr` is the last relay, not the original node. `PUNCH <origin>
  <dest> <card_id> ...` carries the punching node's address explicitly
  (`CardReadout::to_payload`/`parse_payload` in `sportident.rs`), and
  `Command`/`Ack` carry a `commander` field the same way, so the same
  parsing path handles direct and relayed traffic identically, with no
  special-casing, and both `PunchAck` and a command's `Ack` can be relayed
  back toward whoever they're ultimately for. **Heartbeats don't carry an
  origin field yet** — only punch and command traffic relays for now.
- **A relay is enabled with `--relay`; forwarding is best-effort, not
  itself retried at the relay hop.** A relay node re-transmits a punch/
  command (or an ack addressed elsewhere) unchanged toward its own
  `--dest` (uplink) or toward the named target/commander directly
  (downlink), without tracking or retrying that specific hop. Reliability
  still comes from the end-to-end stop-and-wait between the original
  sender and the final consumer (punches) or the bounded retry the
  original commander already runs (commands) — a dropped relay hop just
  means that existing retry fires again, and gets relayed again.
- **Commanding a node other than your current `--dest` now needs a
  `SET_DEST` first.** Command frames route to `--dest` (this node's own
  next hop) rather than straight to the named target, exactly like uplink
  punch traffic already does — that's what makes relaying possible, and it
  makes `CMD` consistent with the existing `POST /send` behavior instead of
  being the one exception that assumed direct reach.
- **Hop-count/TTL is not implemented yet.** Still worth adding as cheap
  insurance against a future misconfigured relay loop, but the current
  fixed, hand-configured topology doesn't need it to function correctly
  today — tracked as a follow-up, not a blocker.
- **Dual-role nodes share one airtime/duty-cycle budget.** A node that is
  both a control point and a relay is carrying its own traffic plus
  whatever it forwards on the same radio, same duty-cycle allowance, same
  battery. That's the real cost of combining the roles — worth planning
  power budget for specifically, rather than assuming a relay node draws
  the same as a plain control-point node.

## RF Parameters

To maximize range, we use the lowest practical bitrate rather than the
fastest. LoRa's spreading factor (SF) and bandwidth (BW) both trade bitrate
for receiver sensitivity — every SF step roughly doubles symbol length and
meaningfully improves sensitivity; halving the bandwidth does the same.

Applied as the default: **SF12 at 125kHz** (433.92MHz, 10dBm, CR 4:5) —
`LOC_SF` on the base station and `STANDARD_SF` (`esp32-node/src/config.rs`,
also the post-boot fallback) on the nodes, both 12 since 0.4.0 (SF11
before). The operator chose SF12 for range (about 2.5 dB more than SF11)
over capacity: every frame takes about twice as long as at SF11 (punch
≈1.5 s, ack ≈1 s, heartbeat ≈1.2 s, beacon ≈1 s), so the base's 10 % duty
cycle allows roughly 300 punch acks per hour instead of ~650. **Changing
the network SF needs the base and every node changed together** (base
`LOC_SF`, nodes' fallback in firmware): a node whose fallback differs from
the base is lost after any missed post-boot check. Not narrower than
125 kHz (e.g. SF12 at 7.8kHz), because:

- **Airtime cost.** Symbol time scales as `2^SF / BW`, so the narrowest
  settings push airtime into multiple seconds per message. That eats into
  the ETSI 433MHz duty-cycle allowance fast, especially with a heartbeat
  every 60s across several field nodes.
- **Crystal drift margin.** These are budget SX1276/RFM9x-class modules,
  not precision-oscillator hardware. Narrower bandwidth leaves less margin
  before frequency drift pushes a signal outside the receiver's filter and
  the packet is simply missed.
- **Diminishing real-world returns.** In forest/hilly terrain, terrain
  attenuation dominates actual range far more than the last few dB of link
  budget — SF7→SF10 buys real range; SF12/7.8kHz buys comparatively little
  further while costing airtime and drift margin.

`LowDataRateOptimize` must be enabled whenever the symbol period exceeds
16ms (true for SF11+ at 125kHz) — `sx127x` computes this automatically from
the configured SF/BW rather than needing it set by hand.

**Airtime, concretely:** a ~30-byte punch frame that took roughly 70ms at
SF7 takes roughly 900ms at SF11 — about a 12x increase. A 60s heartbeat
interval still keeps that comfortably under 2% duty cycle per node, but
this is the number to revisit before shortening `LOC_HEARTBEAT_INTERVAL`
or adding more per-node periodic traffic.

**Changing SF/BW/CR on an already-commissioned node requires physical
access, but not a reflash.** Like sync word and frequency (see "Command
Packets" above), these stay out of scope for remote LoRa command changes —
a bad value could leave a node unable to ever hear the "undo" instruction.
`esp32-node` used to expose `NodeConfig::sf`/`bw_hz`/`cr` (alongside addr/
dest/freq/sync_word) on a boot-time Wi-Fi config portal for this
(`config.rs`/`wifi_config.rs`) — that portal still exists and still works,
but is **disabled by default** now (`wifi-config-portal` Cargo feature) in
favor of the self-healing mechanism below, which needs no operator present
and doesn't cost every boot a fixed 2-minute Wi-Fi window. On `loc-server`,
changing these is unchanged: edit `/etc/loc-server/env`'s
`LOC_SF`/`LOC_BW_HZ`/`LOC_CR` and restart the service — no rebuild
needed. A mismatch between the two ends still means silent
non-communication, no error on either side, so change both together.

**Config verification: a node falls back to a known-good LoRa mode for the
current session instead of possibly staying unreachable.** For
`CONFIG_VERIFY_WINDOW` (30s) after boot, a node re-sends its boot
announcement (`VERSION`, see "Version Reporting" above) every
`CONFIG_VERIFY_RETRY_INTERVAL` (10s) — several attempts, not a single shot,
so one lost packet in either direction can't by itself cause a false "this
config doesn't work" conclusion. `loc-server` replies to *every*
`VersionReport` it receives (whether unprompted or a reply to its own
`VQUERY`) with a `ConfigAck` frame — the node's only proof its current mode
(freq/sf/bw_hz/cr/sync_word) is actually reaching the base station. If no
`ConfigAck` arrives before the window closes, the node reverts those fields
to `NodeConfig::standard_rf()`'s known-good values and reconfigures the
radio — **`addr`/`dest` are untouched**, since those are per-node identity/
topology assigned at commissioning, not part of "the LoRa mode" this
recovers from. **The revert is deliberately NOT saved to NVS** — it only
holds for the rest of the current boot. A power cycle loads the original
value straight from NVS again and re-runs the same 30-second check from
scratch, so a single bad reading (e.g. a burst of interference right at
boot) can't quietly lock a node onto "standard" forever; a config that's
actually broken just reverts again on every boot until it's fixed at the
source — reflashed `default_config()`, the Wi-Fi portal (if enabled), or a
LoRa-triggered settings-mode session (see "Command Packets" above), which
is now the default way to move a node onto a non-default LoRa mode without
physical access at all.

**Available values, for the portal/env file:**

| Axis | Values | Notes |
|---|---|---|
| Spreading factor | 7, 8, 9, 10, 11, 12 | Higher = more range, longer airtime. 11 is the current default. |
| Bandwidth | 7.8, 10.4, 15.6, 20.8, 31.25, 41.7, 62.5, 125, 250, 500 (kHz) | Lower = more range, longer airtime. Below ~20.8kHz risks exceeding this hardware's crystal drift margin (non-TCXO SX1276/RFM9x modules) — packets can simply stop arriving as temperature shifts. 125kHz is the current default; 62.5kHz is the practical next step down if more range is needed, with comfortable drift margin still intact. |
| Coding rate | 4/5, 4/6, 4/7, 4/8 | Higher denominator = more forward error correction (better tolerance of a noisy/marginal link), more airtime overhead. 4/5 is the current default. |

That's 6 × 10 × 4 = 240 raw combinations; the three axes are independent; the table above (not a full cross-product listing) is the useful reference since any SF can be paired with any BW and any CR. `sx127x::Bandwidth::from_hz`/`CodingRate::from_denominator` are the single source of truth both `loc-server` and `esp32-node` validate against, so an out-of-range value is rejected (or, on `esp32-node`'s side, silently kept at its previous value) rather than producing an unpredictable radio configuration.

*(Note: EBYTE E22 module support — a separate `sx126x` driver crate over
UART — has been dropped. Every node, base station included, now runs bare
SX1276/RFM95W modules over SPI, the same hardware and driver the ESP32
field nodes use — see the "Risk 1" section of the ESP32 node design doc
for why this consolidation happened.)*
