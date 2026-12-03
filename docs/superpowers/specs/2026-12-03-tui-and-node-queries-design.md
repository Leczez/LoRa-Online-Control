# lora-tui monitoring and configuration, node query commands, route ping — design

Date: 2026-12-03. Status: draft for approval. Project 1 of 2 (Project 2: nodes
that relay punches, configured from all three UIs — designed separately).

## Intent

The operator wants lora-tui to be a full tool for **configuring and monitoring**
a competition from a terminal (e.g. over SSH), on a par with the web pages, and
wants more radio commands to **ask nodes about themselves**: their settings,
their status right now, the link quality (including through other nodes, to
test relay paths before Project 2 uses them), and a remote reboot.

## Goals

1. lora-tui shows lora-server's state from the moment it attaches: nodes,
   radio, roc-server reachability, competition ID, punch backlog, problems.
2. lora-tui can configure what the web page can: competition ID, expected
   nodes, test card, base-station and node test punches.
3. Four new radio commands, usable from lora-tui and the lora-server page:
   **ask config**, **ask status**, **ping** (direct or along a chosen path of
   nodes / base stations: "route ping"), **reboot**.

## Non-goals

- MeOS / roc-server state in lora-tui (user's choice: lora-tui reads
  lora-server only).
- Nodes relaying punches/commands, per-node relay settings, a routing table
  (Project 2). The route ping forwards only its own ping/pong packets.
- Changing node settings beyond what exists (settings mode stays as is).
- New controls on the competition monitor (it only gains the new data where it
  already shows nodes — optional, see "Left to the builder").

## Anti-goals

- A command that can strand or double-reboot a node.
- lora-tui showing stale or empty data as if it were current.
- Breaking existing lora-tui commands, the `/status.json` fields the web pages
  and competition monitor read, or wire compatibility with nodes that don't
  have the new firmware (they must simply not answer).

## Constraints

- lora-tui talks to lora-server over HTTP only (`HttpRadio` in `backend.rs`,
  polling `/status.json`); today it rebuilds everything from log lines, which is
  why it starts empty and can't show settings.
- lora-server's own "run the TUI directly on the radio when started in a
  terminal" mode (`backend.rs`, `is_terminal()`) has no `/status.json`.
- 433 MHz EU: ~10% duty cycle. At SF11 a short text frame is ~0.7 s on air, a
  ~120-byte reply ~2.5 s. Replies must stay short; queries are operator-driven,
  never periodic.
- ESP32 firmware can't be built here; the user builds and flashes. Mirror
  existing patterns (`VQUERY`/`VERSION`, `CMD`/`ACK`).
- Wire frames for queries are plain text like `VQUERY`/`VERSION`.

## Approaches considered (lora-tui data source)

1. Read the competition monitor's `/api/status` (gets MeOS too, same rules).
2. Read lora-server and roc-server directly, rules duplicated.
3. **Read lora-server only (chosen by the user).** No MeOS view; problems
   limited to what lora-server knows.

To avoid duplicating the problem rules, they move from the `dashboard` crate
into a small shared library crate (`monitor-rules`) used by both; lora-tui
calls it with no roc-server data, which skips the roc-server/MeOS rules (it
must not report "roc-server unreachable" just because it has no roc data —
lora-server's own `roc_reachable` drives that rule).

## Design

### 1. Radio protocol additions (lora-server `protocol.rs` + esp32-node `protocol.rs`)

All text frames, all addressed by an explicit target in the payload (LoRa is a
broadcast medium), none relayed by `--relay` beyond what's stated. A node
without the new firmware ignores them (no reply) — the base shows "no answer".

| Purpose | Request (base → node) | Reply (node → base) |
|---|---|---|
| Ask config | `CFGQUERY <target>` | `CFG <origin> addr=<a> dest=<d> freq_hz=<f> sf=<n> bw_hz=<b> cr=<c> sync_word=<s> tx_power_dbm=<p> hb_interval=<secs>` |
| Ask status | `STATQUERY <target>` | `STAT <origin> bat=<pct>/<mv>\|- si=<0\|1\|-> queue=<n> uptime=<secs>` |
| Ping (direct or routed) | `PING <seq> <path> <rssis>` | `PONG <seq> <path> <rssis>` |
| Reboot | `CMD <target> <commander> reboot=1` (existing command path) | `ACK …` then restart; boot `VERSION` also confirms |

- **Ask config** reports the node's *live* settings (the running config, TX
  power, current heartbeat interval), not a staged settings-mode copy.
- **Ask status** `queue` = punches the node still holds (queued + the one
  awaiting an ack). lora-server records battery/SI from it like a heartbeat.
- **Ping / route ping.** `path` = the full route as comma-separated addresses
  from the originating base station to the target, e.g. `1,10,12` (max 5
  entries = 4 hops; longer is rejected by sender and ignored by receivers).
  `rssis` = comma-separated RSSI in dBm, one per hop received so far (empty =
  `-`). Each station that receives a `PING` whose path has *it* as the next
  entry after the sender appends the RSSI it received at; if it's the last
  entry it answers `PONG` with the same `seq`/`path`/`rssis` back toward the
  previous entry, else forwards the `PING` to the next entry. `PONG` travels the
  path in reverse the same way, each hop appending RSSI. The originator matches
  `seq`, computes round-trip time, and has one RSSI per hop in both directions
  (`n` hops out + `n` back). Forwarding is immediate and best-effort; no
  retries (the operator re-pings). Both esp32-node and lora-server (with or
  without `--relay`) forward and answer pings.
- **Reboot**: a new `Setting::Reboot` in the apply-immediately tier. The node
  acks, waits for the ack's transmission to finish (it's synchronous), then
  restarts. lora-server treats a `VERSION` announcement from that node as an
  ack too (the boot announcement), so a lost ack doesn't cause a retry that
  reboots it again. The UI asks "are you sure?" first.

Only nodes answer `CFGQUERY`/`STATQUERY` (lora-server's settings are on its
page already); lora-server does forward and answer pings.

**Who acts on a ping** (every station in range hears every packet): station
`me` acts on a `PING` only if `me` appears in `path` at index `i > 0` and the
radio-layer sender is `path[i-1]`; on a `PONG` only if `me` is at index
`i < len-1` and the sender is `path[i+1]`. Everyone else ignores it. The
originator is `path[0]`; `seq` is its own counter.

### 2. lora-server: commands, state, API

- Daemon commands (the internal command channel): `CFGQUERY <addr>`,
  `STATQUERY <addr>`, `PING <path>` (path without the own address prepended,
  e.g. `10,12`), `REBOOT <addr>`.
- Per-node results in `DaemonState`, exposed in `/status.json` under each node
  (additive): `config` (last `CFG` as key→value plus `secs_ago`), `status`
  (last `STAT`: queue, uptime, plus `secs_ago`), `pings` (last result per path:
  path, `rssis` out/back, `rtt_ms`, `secs_ago`, or `pending`/`no answer` after
  a timeout of 4 s × hops), `reboot` (`requested`/`acked`/`rebooted` + age).
  Query results for an unknown node also create the node entry.
- HTTP routes (form-encoded, like the others): `POST /askconfig` (`addr`),
  `POST /askstatus` (`addr`), `POST /ping` (`path`, e.g. `12` or `10,12`),
  `POST /reboot` (`addr`).
- lora-server page node cards: buttons Ask config, Ask status, Ping (with an
  optional "via" field), Reboot (confirm); results shown in the card.

### 3. lora-tui

Restructured around a `/status.json` snapshot instead of only log lines
(`HttpRadio` already polls it every 500 ms — it passes the whole snapshot to the
UI too). The existing log-line handling stays for the Traffic view and for
compatibility.

Layout (80×24 minimum, wider uses the space):

```
┌ lora-server 192.168.0.134  radio ✓  roc-server ✓  competition 10  waiting 0 ┐
│ 2 problems: Node 12 silent for 6 min · Node 14 not heard since start        │
├ [Nodes] Traffic ────────────────────────────────────────────────────────────┤
│ Node  Heard    Signal  Batt  SI  Punches  Version   Test punch             │
│>10    12 s     -72     83%   ✓   41       0.2.0     fetched                │
│ 11    2 min    -98     70%   ✗   3        0.2.0                            │
│ 12    6 min    -110    40%   ✓   12       0.1.0                            │
│ 14    never                                                                 │
├ Node 10 ────────────────────────────────────────────────────────────────────┤
│ config 3 min ago: freq 433.92 MHz SF11 BW125 CR4/5 sync 0x12 10 dBm hb 60s  │
│ status 1 min ago: queue 0, up 3 h 12 min                                    │
│ ping 1→10: −72/−70 dBm, 1.4 s    ping 1→10→12: −72,−104 / −101,−70, 6.1 s   │
├ Send ───────────────────────────────────────────────────────────────────────┤
│> /ping 12 via 10_                                                           │
└─────────────────────────────────────────────────────────────────────────────┘
```

- **Status line** (always visible): lora-server address, radio, roc-server
  reachable, competition ID, punches waiting; second line: problem count and
  messages, coloured by level (red/yellow), "All OK" in green.
- **Views** switched with Tab (or 1/2): **Nodes** (table, worst first like the
  monitor; ↑/↓ selects; the selected node's details pane shows config, status,
  pings, reboot state) and **Traffic** (today's log view, scrollable as now).
- **Starts with data**: the first `/status.json` fills nodes, settings and the
  log history (the existing `seq` mechanism already avoids duplicates).
- **Disconnected**: if `/status.json` fails, the status line says
  "lora-server not answering, last data N s ago" and keeps the last data.
- **Commands** (added; existing ones unchanged; `/help` lists all):
  - `/expected 10,11,12` (empty clears), `/testcard <n>` (empty clears)
  - `/nodetestpunch <addr> [station]`
  - `/testpunch <card> <station> <time_s|HH:MM[:SS]>`
  - `/askconfig <addr>`, `/askstatus <addr>`
  - `/ping <addr> [via <a,b,…>]`
  - `/reboot <addr>` → asks "Reboot node N? y/n" in the input line
  - In the Nodes view, keys act on the selected node: `c` ask config, `s` ask
    status, `p` ping, `t` test punch, `r` reboot (with confirm).
- The direct-radio TUI mode (lora-server started in a terminal) keeps working
  with today's panels; the new views need the attached mode (the
  normal deployment). The status line says so in direct mode.

### 4. Shared problem rules

New workspace crate `monitor-rules` (lib) containing today's
`dashboard/src/rules.rs` + `status.rs` unchanged in behaviour; `dashboard`
depends on it. `problems()` takes `roc: Option<Result<&RocStatus, &str>>`:
`None` = "no roc-server data available here" → roc-server/MeOS/competition-
mismatch rules skipped, and the roc-server reachability rule uses lora-server's
`roc_reachable` only. Existing dashboard tests move with it and keep passing.

### 5. Docs

Protocol doc: the new frames (table above, route ping semantics, hop limit,
reboot confirmation via `VERSION`), new HTTP routes and `/status.json` fields.

## Testing

- Unit tests: encode/parse of every new frame in both `protocol.rs` copies
  (node copy run on the host as before), route-ping hop logic as a pure
  function (`next_hop(path, me, from) -> Action{Forward(to), Answer, Ignore}`
  with RSSI appending), hop-limit rejection, reboot ack-by-VERSION, result
  storage/timeouts in `DaemonState`, the new HTTP routes against a real server,
  `monitor-rules` with `roc = None`.
- lora-tui: the snapshot → view-model functions (table rows, status line,
  details text, problem line) as pure functions with tests; rendering checked
  by running lora-tui in tmux against a local lora-server (no radio) and against
  the base station, capturing the screen at 80×24 and 120×34.
- Firmware: built and flashed by the user; checked live: ask config, ask
  status, ping node 10 directly, route ping via a second node when available,
  reboot with confirmation.

## Left to the builder

- Exact key bindings beyond those listed, colours, column widths.
- Ping timeout constant (≥ 4 s per hop at SF11) and how many past ping results
  to keep per node (at least the latest per distinct path).
- Whether the competition monitor's node cards show the new config/status/ping
  data (nice to have; no new controls there).
