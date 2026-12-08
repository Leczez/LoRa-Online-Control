# Merge lora-server, roc-server and the competition monitor into LoRa Online Control — design

Date: 2026-12-09. Status: draft for review (agreed in conversation: merge
first, then the ESP32 base station; option B — all three services in one;
name "LoRa Online Control"; the Pi will not be used as a node, relay or —
once the ESP32 base works — a base station).

## Intent

Today the base side is three programs: **lora-server** (radio network, node
management, punch buffer, page :8082, lora-tui's backend), **roc-server**
(punch store per competition, the `/roc` and `/mip` routes MeOS polls, page
:8080) and **dashboard** (the competition monitor, :8090, which fetches the
other two's `/status.json` and forwards actions to them). They were split
because lora-server had to sit next to the radio (Pi SPI) while roc-server
had to be wherever MeOS could reach it.

The next project replaces the Pi with a battery-powered ESP32 node acting as
a remote radio (cheaper, no overheating, placed for coverage). The radio
then reaches the server over the network, so the split no longer buys
anything and costs a push queue, two databases, two competition IDs,
cross-health-checks, three containers, three settings families and three
pages. The user wants one program — **LoRa Online Control** — that the
ESP32 base will later connect to, running in the cloud or on a machine on
the local network.

## Goals

1. One program `lora-online-control` (one binary, one container, one
   settings file, one SQLite database) that does everything the three do
   today, with the Pi's wired radio and SI reader still supported.
2. A received punch is stored once, directly where MeOS reads it — no push
   queue, no "roc-server unreachable" state.
3. One address serving three pages: **Radio** (today's lora-server page),
   **MeOS** (today's roc-server page) and **Monitor** (today's competition
   monitor), linked to each other; lora-tui attaches to it.
4. MeOS keeps polling the same `/roc` and `/mip` routes with the same
   responses; on a Pi setup its configured address doesn't change (:8080).
5. Upgrading a deployed Pi is `deploy.py` as usual: settings migrated,
   existing punches and stored competitions carried over, nothing manual.

## Non-goals

- The ESP32 base station / remote radio (next project; this design must not
  block it — the radio stays behind the existing `Radio` abstraction).
- Authentication / a public (VPS) deployment — comes with the ESP32 base
  project, which needs it.
- Changing the LoRa wire protocol or node firmware (beyond the update port,
  §3).
- Running the program as a field node or relay (dropped, §2). Removing the
  Pi's wired radio and SI reader — they stay until the ESP32 base works and
  go in that project.
- Redesigning the three pages; they move as they are, plus navigation.

## Anti-goals

- Losing punches or stored competitions in the upgrade.
- MeOS seeing anything different on `/roc` or `/mip` (other than host/port
  if the operator moves the server).
- A deployed Pi that needs hand edits after `deploy.py`.
- A crash in one part silently stopping the others while the process stays
  up (one process is fine; a dead thread is not).

## Constraints

- SemVer (CLAUDE.md): removed routes, `/status.json` fields and renamed
  settings are breaking → **0.5.0** (MINOR while 0.x), bumped in its own
  commit; deploy order / host effects noted in the commit and the protocol
  doc.
- Rust workspace: `lora-server` (~9,500 lines, tiny_http + rusqlite + serde,
  radio via `sx127x`/`sx126x`), `roc-server` (~1,700: `store.rs`, `roc.rs`,
  `mip.rs`, `activity.rs`, `main.rs` incl. page), `dashboard` (~serves
  `assets/index.html`, forwards to the other two, runs `monitor-rules`),
  `monitor-rules` (shared lib, already used by lora-tui).
- Both databases are SQLite with a `punches` and a `settings` table; roc's
  punch ids are AUTOINCREMENT and must never be reused (MeOS fetches by id).
- Existing routes that collide: `/`, `/status.json`, `/setcompetitionid`
  exist in both lora-server and roc-server.
- Deploy: `scripts/deploy.py` (validated env files `/etc/lora-server/env`,
  roc-server's and dashboard's), `compose/*.yml`, podman, journald.

## Approaches considered

- **A. Merge lora-server and roc-server, keep the monitor separate** — it
  keeps watching from outside, but leaves two programs and the forwarding
  plumbing.
- **B. Merge all three (chosen).** One program; if it dies the monitor page
  doesn't load (noticed as a dead page rather than a red warning). Most of
  `dashboard/` is fetch-and-forward plumbing that disappears; its rules are
  already in `monitor-rules`.
- **Keep two programs, always deploy together** — cheap, but keeps the
  duplicated store, push queue and competition ID; rejected once the Pi is
  no longer required next to the radio.

## Design

### 1. Program and code layout

- The `lora-server` crate becomes the `lora-online-control` crate/binary
  (directory renamed; `lora-tui` stays a binary of it, as today).
- roc-server's `store.rs`, `roc.rs`, `mip.rs`, `activity.rs` move in as
  modules under `meos/` (unchanged where possible, with their tests); its
  page becomes the MeOS page.
- The dashboard's `assets/index.html` becomes the Monitor page; its
  `/api/*` forwarding is replaced by direct calls into the program.
- Crates `roc-server` and `dashboard` are removed; `monitor-rules` stays a
  library (the problem rules now take the merged status).

### 2. One database, punches stored once

- One SQLite file (`LOC_DB`, default `/var/lib/lora-online-control/loc.db`)
  holding roc's `punches` table (per competition, AUTOINCREMENT ids, MeOS
  fetch state) and one `settings` table (competition_id, expected_nodes,
  test_card_id, base_tx_power_dbm, …).
- A punch received over LoRa (or from the local SI reader, or a test punch)
  is inserted into that table in the same step that today buffers it; the
  ack to the node is sent once the insert has committed (same guarantee as
  today's buffer).
- `pusher.rs`, `punch_buffer.rs`' push bookkeeping, `LORA_PUSH_*`, the
  health checks between the programs (`health.rs`, `LORA_ROC_HEALTH_URL`,
  `ROC_SERVER_LORA_HEALTH_URL`, the :8081 health listener) and roc's
  `POST /punches` are removed.
- **Base station only.** The field-node and relay roles are removed: no
  outbox of local punches sent over LoRa (`unsent_local`/`next_local_batch`
  and their sent/ack state), no forwarding, no `LORA_RELAY`, `LORA_DEST`,
  `/setdest`. Punches from the base's own SI reader and test punches go
  straight into the punch table. Commands, queries and pings are sent
  addressed to their target node (nodes match the target inside the frame,
  so deployed firmware is unaffected). `LORA_ADDR` stays (the base's own
  address).
- No duplicate detection is added (neither store has one today: a punch a
  node resends after a lost ack reaches MeOS twice, as now). Adding it would
  change what `/roc` and `/mip` return; a separate decision if wanted.

### 3. Routes and pages

- One listener, `LOC_LISTEN`, default `0.0.0.0:8080` (MeOS's port today).
  It also listens on `0.0.0.0:8082` (`LOC_LEGACY_LISTEN`, empty = off) so an
  un-updated lora-tui attaches and — more importantly — **nodes in the field
  still find firmware updates**: their update address is built in as
  `http://lora-base-station.local:8082` (`esp32-node/ota.env`,
  `build.rs`). New firmware images use :8080 (`ota.env.example`, the
  `build.rs` default and the user's `ota.env`). The legacy listener stays on
  by default until a later release removes it, and that release notes that
  every node must have been updated first.
- Pages: `/` Radio, `/meos` MeOS, `/monitor` Monitor — each with a small
  nav to the other two.
- MeOS: `/roc` and `/mip` unchanged.
- Today's lora-server routes keep their paths (`/settime`, `/update`,
  `/setbasepower`, `/askconfig`, …, `/firmware/…`). roc-server's
  `/clearcompetition` keeps its path. `/setcompetitionid` is one route
  (the two did the same thing).
- Monitor's `/api/status` → served from the program's own state (same JSON
  shape as today minus the forwarding errors); its actions call the routes
  above directly (no `/api/settime` etc.).
- `/status.json`: today's lora-server fields, plus `meos` = today's
  roc-server status object (punch counts, MeOS polling, rejected/unfetched,
  stored competitions), plus `problems` (the monitor rules, as the monitor
  returns them today). Removed: `roc_reachable`, `push`.
- `/health` → 200 "ok".

### 4. Settings

- Prefix `LOC_` for everything: `LORA_SF` → `LOC_SF`, … , `ROC_SERVER_*` and
  `DASHBOARD_*` likewise (`DASHBOARD_NODE_WARN_SECS` →
  `LOC_MONITOR_NODE_WARN_SECS`, etc.). Settings that only existed for the
  split are removed (`LORA_PUSH_TO`, `LORA_PUSH_INTERVAL_SECS`,
  `LORA_ROC_HEALTH_URL`, `LORA_HEALTH_LISTEN`, `LORA_DASHBOARD_URL`,
  `ROC_SERVER_LORA_HEALTH_URL`, `ROC_SERVER_DASHBOARD_URL`,
  `DASHBOARD_LORA_URL`, `DASHBOARD_ROC_URL`, health intervals).
- For 0.5.x the program also reads the old names when the new one is unset
  and logs a warning per old name used.
- One env file `/etc/lora-online-control/env`; `deploy.py` builds it from
  the three existing files on the host (renaming, dropping the removed
  ones), validates it, and leaves the old files in place.

### 5. Upgrade of existing data

Where the old data is: lora-server's buffer at `/var/lib/lora-server/
punches.db` on the host; roc-server's at `/data/punches.db` inside the podman
volume `roc-server-data` (set by roc-server's Containerfile, not its env).
For 0.5.x the compose service mounts that volume read-only at
`/var/lib/roc-server-import`; `deploy.py` stops and removes the old
containers before starting the new one, so nothing writes to it during the
import.

On start, when `LOC_DB` doesn't exist yet and an old file does: import
roc-server's `punches` (keeping ids and fetch state; AUTOINCREMENT continues
after the highest id) and settings, then lora-server's buffered punches
**not yet pushed** as new rows under **roc-server's competition ID** (the
one MeOS asks for; lora-server's buffer rows carry no ID — the pusher tags
them at push time), then lora-server's other settings. The competition ID is
roc-server's; if lora-server's differs, the import logs both (a mismatch is
usually why punches were stuck). No deduplication (see §2). One transaction; on failure the
program refuses to start and logs why. Old files are left untouched as a
backup; the import is logged with counts.

### 6. Deploy

- One compose service and container `lora-online-control` (rootful,
  privileged, host network, `/dev`, `/run/udev`, `/etc/localtime` and the
  data volume — today's lora-server service), `compose/all.yml` and the
  three old services replaced.
- Every live setup runs all three on one host (`lora-base-station`);
  `deploy.py` upgrades only that shape and otherwise stops with a message
  saying what to move by hand.
- `deploy.py`: targets `lora-online-control` (and `all`), builds both node
  firmware images as today, stops and removes the old three containers on
  upgrade, migrates env (§4), keeps the fingerprint skip.
- lora-tui's default server becomes `http://127.0.0.1:8080`.

### 7. Docs and version

README, protocol doc (web API, competition monitor, settings), device docs
that name lora-server/roc-server; a short "upgrading to 0.5.0" section (what
changes on the host, MeOS address unchanged on a Pi). VERSION → 0.5.0 in its
own commit.

### 8. Looking ahead: several ESP32 base stations

The next project lets several ESP32 bases connect at once, over 4G or Wi-Fi.
Not built here, but nothing in this merge may assume exactly one radio for
good: keep the radio behind the `Radio` abstraction and keep per-node
signal data (RSSI, last heard) in a shape that can later be kept per base.
That project brings duplicate filtering (the same punch heard by two bases),
choosing one base to ack and to carry commands for a node, beacon timing
between bases, and per-base status on the Monitor.

## Testing

- Moved tests keep passing (roc store, `/roc`, `/mip`, monitor rules,
  lora-server's 220).
- New: a LoRa punch is stored and visible on `/roc` and `/mip` before the
  ack is sent; duplicates are stored once; `/status.json` has `meos` and
  `problems`; the three pages and their nav; old setting names are read with
  a warning; the import (roc ids preserved, unpushed buffer rows added once,
  refuses on a corrupt file, skipped when `LOC_DB` exists); legacy :8082
  listener; `deploy.py` env migration from the three old files (tests in
  `scripts/test_deploy.py`).
- Live (user): deploy to the Pi over 0.4.0 data; MeOS keeps fetching;
  lora-tui attaches; the Monitor shows the same problems as before.

## Left to the builder

- Module names and how the three pages share their nav/CSS.
- Thread structure (the web server and the radio loop as today; whatever
  roc-server's threads did folds in).
- Exact JSON of `/status.json`'s `meos` (today's roc-server status object as
  is is the default).

## Calls I made (for the user to check)

- Name: binary/container/crate `lora-online-control`, settings prefix
  `LOC_`, lora-tui keeps its name.
- Field-node and relay roles dropped; commands addressed straight to the
  target node.
- Port 8080 for everything (MeOS unchanged on a Pi), 8082 kept as a legacy
  listener for 0.5.x only.
- Old setting names still read during 0.5.x, with a warning.
- Import: roc-server's competition ID wins; stuck lora-server punches go
  under it; a mismatch is logged.
- No duplicate detection added.
- :8082 stays on by default (nodes' firmware updates), new firmware uses
  :8080.
- Upgrades only the all-on-one-host setup.
- Version 0.5.0.
