# Race monitoring dashboard, service page polish, node test punch — design

Date: 2026-12-03. Status: draft for approval.

## Intent

During a race the operator (one person, on a phone or a laptop) needs to know
at a glance that the system works, and to be told — loudly and specifically —
when it doesn't. The two failures that matter (the operator's words): **a node
going silent**, and **MeOS not getting punches**. Configuration is still needed
occasionally, mid-race if it has to be, but it's the exception.

Separately, the operator wants to **make a node send a test punch** from the
base station, so a control can be proven to work end to end (node → radio →
lora-server → roc-server → MeOS) without walking out to it with an SI card.

## Goals

1. A **separate dashboard app** — the monitoring view — showing both services
   on one screen: an overall status banner, one card per node, and the punch
   chain to MeOS with *where* it's broken when it is.
2. **Polished service pages** (lora-server :8082, roc-server :8080) — these stay
   the place for configuration: phone-friendly, short hints, forms that don't
   get wiped by auto-refresh, sensible inputs.
3. A **node test punch**: a button on each node's dashboard card that makes that
   node send a synthetic punch over LoRa, which then travels the real pipeline.

## Non-goals

- Authentication or HTTPS. Everything stays LAN/VPN-only, as today.
- Configuration in the dashboard. It links to the service pages instead. The
  only action it performs is the node test punch.
- Historical charts, result handling, anything MeOS already does.
- A JavaScript build toolchain (see Approaches).

## Anti-goals (would make this a failure even if it works)

- A warning that's always on, or flaps, so the operator learns to ignore it.
- The dashboard looking healthy while punches aren't reaching MeOS.
- A test punch that shows up as a real runner's result, or is duplicated.
- Breaking the existing HTTP API that `lora-tui` uses (`/status.json`, `/send`,
  `/sendbin`, `/setdest`, `/cmd`, `/setcfg`, `/queryversion`, `/testpunch`,
  `/setcompetitionid`) or what MeOS polls (`/roc`, `/mip`).

## Constraints

- Both services are Rust with `tiny_http` and server-rendered HTML in
  `format!` strings (`lora-server/src/web.rs`, `roc-server/src/main.rs`). They
  run as podman-compose containers (`compose/*.yml`), deployed by
  `scripts/deploy.py`.
- roc-server may later run on a different machine (the OptiPlex, see
  `docs/superpowers/specs/2026-09-03-basestation-rack-design.md`), so nothing
  may assume the services share a host.
- **The ESP32 firmware can't be compiled or tested in Claude's environment** (no
  xtensa toolchain). Firmware changes are written here and built/flashed by the
  user. Keep them small and mirror existing patterns closely.
- Phone first: usable at ~360–430 px wide, no horizontal page scroll.

## Approaches considered

1. **Polish each service's page in place** — warnings, phone layout, link the
   two pages. Small, but the operator flips between two pages to answer "is
   everything OK?".
2. **One combined dashboard served by lora-server**, which pulls roc-server's
   status server-side. One page, no new service; couples monitoring into
   lora-server.
3. **A separate dashboard app** — its own service reading both services'
   status. Most flexible; one more thing to deploy.

**Chosen: 1 + 3** (the user's pick). The dashboard (3) is for watching; the
polished service pages (1) are for configuring. 2 was not chosen.

**Dashboard implementation (Claude's call):** a small Rust workspace crate
`dashboard`, also `tiny_http`, serving one static HTML/CSS/JS page (embedded
with `include_str!`) and proxying the two services' APIs. Plain JavaScript, no
build step. Reasons: matches the rest of the repo (Rust, tiny_http, podman),
no Node toolchain to install or keep current, and the page is small. Proxying
(rather than the browser calling both services directly) avoids CORS, means
only one address/port has to be reachable from the phone, and keeps working
when roc-server moves to another machine.

## Design

### 1. Dashboard service (`dashboard/`)

- Config via env (and CLI flags, same pattern as the other services):
  `DASHBOARD_LISTEN` (default `0.0.0.0:8090`), `DASHBOARD_LORA_URL` (e.g.
  `http://127.0.0.1:8082`), `DASHBOARD_ROC_URL` (e.g. `http://127.0.0.1:8080`).
- Routes:
  - `GET /` — the page.
  - `GET /api/status` — fetches both services' `/status.json` (short timeout,
    ~2 s each), returns `{ lora: <json or null>, lora_error, roc: <json or
    null>, roc_error, fetched_at }`. A service that doesn't answer is a
    first-class state, not an exception.
  - `POST /api/nodes/<addr>/testpunch` — forwards to lora-server's new endpoint
    (below) and returns its result.
- New compose file `compose/dashboard.yml` (host networking, `restart: always`,
  like the others), added to `compose/all.yml`, and supported by
  `scripts/deploy.py` (new env file `/etc/dashboard/env`).

### 2. Dashboard page

Polls `/api/status` every ~3 s with `fetch` (no page reloads). Layout, top to
bottom:

```
┌──────────────────────────────┐
│ ● ALL OK  /  2 PROBLEMS      │  banner: green / orange / red, one line per problem
├──────────────────────────────┤
│ Nodes                        │
│ ┌ Node 10 ─────────── ● ok ┐ │  one card per node, worst first
│ │ heard 12 s ago  −72 dBm   │ │
│ │ battery 83 %   SI ✓       │ │
│ │ punches 41, last 2 min    │ │
│ │ [Send test punch]         │ │
│ └───────────────────────────┘ │
├──────────────────────────────┤
│ Punches → MeOS               │
│ lora-server ✓ → roc-server ✓ → MeOS ✓ (polled 4 s ago)
│ waiting: 0 to push, 0 for MeOS
├──────────────────────────────┤
│ Recent punches               │  card · control · time · node · in MeOS ✓
├──────────────────────────────┤
│ Settings: lora-server · roc-server (links)
└──────────────────────────────┘
```

**Status rules** (thresholds are Claude's calls, configurable via env so they
can be tuned without a rebuild):

| Problem | Orange | Red |
|---|---|---|
| Node silent (time since last heartbeat or punch) | > 150 s (2.5 × the 60 s heartbeat) | > 300 s |
| lora-server not answering the dashboard | — | any |
| Radio not ready (lora-server `radio_ready: false`) | — | any |
| roc-server unreachable (from lora-server or the dashboard) | — | any |
| Punches waiting to be pushed lora-server → roc-server | oldest > 15 s | oldest > 60 s |
| MeOS hasn't polled roc-server | > 45 s | > 120 s, or never since start |
| MeOS polls rejected (wrong competition ID) | — | any in the last 2 min |
| Punches stored but not yet fetched by MeOS | oldest > 30 s | oldest > 90 s |

The banner lists each active problem as one plain sentence ("Node 12 silent
for 6 min", "MeOS hasn't fetched 3 punches for 2 min", "MeOS is polling with
competition ID "abc", expected "test-2026"").

**Expected nodes (decided by the user):** lora-server keeps a saved list of
expected node addresses (§6). The dashboard shows a card for every expected
node plus any other node heard. An expected node that has **never been heard**
since lora-server started is red after a grace period of 300 s from
lora-server's start ("Node 14 not heard since start"), then follows the
normal silent-node rule once heard. A heard node that isn't on the list is
shown normally with a small "not in expected list" note — never red for that
alone.

Battery is shown but doesn't drive the banner (prototype readings are noise; the
new boards' fuel gauge will fix that — a low-battery warning can be added then).

**Test punch button:** asks for confirmation, sends, then shows the state on
the card: "sent to node" → "arrived at base" → "in roc-server" → "fetched by
MeOS", by matching the test card number + node address in the status data. Gives
up with a clear message after ~2 min.

### 3. Status data the dashboard needs (additions to `/status.json`)

Existing fields stay as they are; these are added.

**lora-server:**
- `nodes[].last_rssi` updated from **heartbeats too** (the radio driver doesn't report SNR, so no SNR field) (today only
  punches update it, so it's always null — a bug).
- `nodes[].last_heard_secs_ago` (heartbeat or punch, whichever is newer).
- `push`: `{ unsent: n, oldest_unsent_secs_ago, last_push_ok_secs_ago,
  last_push_error, last_push_error_secs_ago }` — from the punch buffer/pusher.
- `test_card_id` (see §5) and `pending_node_test_punches`: per node, the last
  requested test punch and its state (`commanded`, `acked`, `received`).
- `heartbeat_interval_secs` (its configured expectation, for the thresholds).

**roc-server:**
- `meos`: `{ last_poll_secs_ago, protocol: "roc"|"mip", last_poll_last_id,
  last_rejected_secs_ago, last_rejected_competition_id }`.
- `store`: `{ latest_id, unfetched: n, oldest_unfetched_secs_ago }` for the
  current competition, where "fetched" = id ≤ the newest `lastId` MeOS has
  polled with.
- `recent_punches`: the last ~30 punches of the current competition:
  `{ id, card, station, time_s, source, received_secs_ago, fetched: bool }`.
- `competition_id`.

### 4. Service page polish (approach 1)

Both pages:
- **Phone layout:** tables become stacked cards below ~600 px; no horizontal
  scroll (the node table currently clips 5 of its 9 columns on a phone).
- **Short hints:** the long explanation paragraphs shrink to one line, with the
  detail behind a `<details>` "more" toggle.
- **No wiped forms:** replace `<meta http-equiv="refresh">` with a small script
  that re-fetches `/status.json` and updates only the status/log sections, so a
  half-typed form survives.
- **Link to the dashboard** at the top (URL from an optional env var; hidden if
  unset).

lora-server specifically:
- The base-station test punch form: time defaults to **now**, entered as
  `HH:MM:SS` (converted to seconds since midnight server-side); station and
  card get sensible defaults (card = the test card number).
- Node table shows "heard N s ago" and RSSI (fixed as above).
- Settings for the test card number (§5) on this page.

roc-server specifically:
- Shows the MeOS poll state and recent punches (same data as §3) — useful when
  someone looks at roc-server directly.

### 5. Node test punch (firmware + protocol + lora-server)

**Wire:** a new command setting on the existing command path (`Frame::Command`,
`CMD <target> <commander> <key>=<value>`, acked with `ACK …`, retried by the
base
until acked — see the protocol doc's "Command Packets"):
`testpunch=<card>/<station>/<time_s>`. It's in the "apply immediately" tier
(it can't strand a node).

**Node (`esp32-node`):**
- `protocol.rs`: add `Setting::TestPunch { card_id, station, time_s }` with
  encode/parse and unit tests, mirroring the existing settings.
- `main.rs`: on that command, ack it and push a synthetic `CardReadout { card_id,
  punches: [ControlPunch { station, time_s }] }` onto `punch_queue` — from there
  it's sent by the normal PUNCH/PACK stop-and-wait path, exactly like a real card.
- **No duplicates:** the base resends until it sees the ack, so the node keeps
  the last test punch's `(card, station, time)` and ignores an identical repeat
  (re-acking it).

**lora-server:**
- `POST /nodetestpunch` (form or JSON: `addr`, optional `station`) — builds the
  command with the configured test card, `time_s` = now (local seconds since
  midnight), station = the given one or a default, and sends it through the
  existing command retry machinery. Returns immediately; progress shows in
  `/status.json` (§3).
- A configurable **test card number** (`LORA_TEST_CARD_ID`, editable on the
  page like the competition ID), used for both base-station and node test
  punches. Default: none set → the test punch buttons say "set a test card
  number first". This stops a test punch landing on a real runner's card by
  accident.
- When a PUNCH from a node carries the test card, it's processed normally (so it
  does reach MeOS — that's the point) and also marks that node's pending test
  punch as `received`.

**Station number for a node test punch (Claude's call):** a node doesn't know
which control it stands at, so the button sends station = the node's LoRa
address by default, editable in the confirm step.

### 6. Expected nodes list (lora-server)

- Saved list of node addresses, set on lora-server's page (a comma-separated
  field, like the competition ID form) and via `POST /setexpectednodes`.
  Persisted across restarts in lora-server's existing persistent state
  (alongside its punch buffer) — not only in env — so a mid-race restart
  keeps it. Optional initial value from `LORA_EXPECTED_NODES` if nothing is
  saved yet.
- Exposed in `/status.json` as `expected_nodes: [10, 12, …]` and
  `started_secs_ago` (for the never-heard grace period).
- Empty list = feature off: the dashboard tracks heard nodes only.

**Docs:** add `testpunch` to `docs/protocols/lora_online_control_protocol.md`
(Command Packets) and the new endpoints to its web API section.

## Testing

- Rust unit tests for: the new `Setting` encode/parse (both the node and
  lora-server copies, which must agree), the status rules (pure function from
  the combined status JSON to a list of problems — the heart of the
  dashboard, tested with fixtures for each row of the table), `HH:MM:SS`
  parsing, roc-server's fetched/unfetched computation, and duplicate test-punch
  suppression (as a pure helper).
- lora-server and roc-server: existing tests keep passing; the API endpoints
  `lora-tui` uses keep their shapes (existing fields unchanged, only additions).
- Dashboard page: checked in a headless browser at phone (390 px) and laptop
  widths against the live base station, including the "service down" states
  (stop a container) and a test punch from base station → MeOS.
- Firmware: written to compile in principle, but **built and flashed by the
  user**; the node test punch is verified on the real node (the dashboard
  shows the four progress steps, and the punch appears in MeOS with the test
  card).

## Left to the builder

- Exact visual design (colours, type, spacing) within "phone first, readable at
  a glance, works in sun on a phone": high contrast, large status text.
- Status-rule threshold defaults beyond those listed; env var names for them.
- Whether the roc-server `recent_punches` list and MeOS state are rendered on
  roc-server's own page as cards or a compact table.
- Where exactly the expected-nodes list is persisted, as long as it survives a
  lora-server restart and container recreation (the data volume).
