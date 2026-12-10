# LoRa Online Control relay (`loc-relay`) — design

Part 2 of the LoRa gateways work (part 1: `2026-12-09-esp32-lora-gateway-design.md`).
Status: awaiting approval.

## Intent

A remote LoRa gateway (an ESP32 with a 4G/Wi-Fi uplink, deep in a forest)
must reach the local LoRa Online Control server even though that server runs
on a machine behind a router. A small program on the VPS, `loc-relay`, sits
between them: gateways sync to it over the internet, the local server pulls
from it. The relay stores and forwards; it has no pages and no node logic.
The local server stays the one place where every node and gateway shows up.

## Decided with the user

- A new small program/crate/container `loc-relay` (not a mode of loc-server:
  the VPS is the one internet-facing machine and shouldn't carry MeOS/Monitor
  code).
- **The competition ID is the gateway's key.** A gateway's "internet server
  key" is its competition ID; the relay keeps punches, commands and gateway
  health separate per competition ID; the local server pulls with its current
  competition ID. No separate pull key.
- **Any competition ID is accepted** — no create/remove, no registry. An ID
  exists once a gateway syncs with it.
- **Clearing** one competition ID's stored punches (and queued commands) must
  be possible. It needs no management key: knowing the competition ID (the
  key) is enough, like syncing or pulling.
- The gateway acks LoRa punches itself; the relay needn't ack on air. A
  gateway deletes a punch when the relay confirms it (stored on the relay).
- All nodes and their health show up on the local server; the relay only
  relays.
- HTTPS via Caddy in the relay's compose file (automatic certificates);
  plain HTTP stays the local mode.

## Goals

1. Punches from a remote gateway reach the local server's MeOS store with
   no loss and no duplicate, however long the local server was off or the
   relay was unreachable (within the caps below).
2. Commands (CFG queries, SI clock, node update, ping, gateway Update /
   Reboot / TX power) typed on the local server reach a remote gateway
   within a few seconds.
3. Remote gateways appear on the local server's Gateways section and in the
   Monitor exactly like local ones, and a silent gateway is noticed (the
   "hasn't synced for N s" rule).
4. Anyone who knows a competition ID can clear that ID's punches, from a
   page on the relay or from the local server's page.
5. Nothing on the relay can fill the VPS's disk.

## Non-goals / anti-goals

- Several gateways sharing nodes (part 3).
- Firmware updates of remote gateways through the relay (an internet-mode
  gateway still downloads updates from its `local_url`; unchanged).
- Accounts, admin/management keys, per-competition secrets, rate-limiting by
  IP, TLS inside the relay (Caddy does it).
- Node health, pages, MeOS/ROC endpoints on the relay.
- Anti-goal: a relay outage or restart must never make a gateway drop or
  double a punch; the relay must never ack a punch it hasn't durably stored.

## Approaches considered

- Own program `loc-relay` (**chosen**): small, one job, shares the sync
  message types with `loc-gateway-core`.
- A relay mode in `loc-server`: one image, but the whole server (MeOS,
  Monitor, SI code) on a public machine.
- Gateways connect straight to the local server (VPN/port forward): no
  relay, but needs the home network reachable; rejected by the user's
  requirement of a VPS relay.

## Design

### Shape

```
remote gateway ──HTTPS──▶ Caddy ─▶ loc-relay ◀──HTTPS (outbound pull, 1/s)── local loc-server
   (same /gateway/sync                (SQLite)                                  (GatewayHub, MeOS)
    protocol as today)
```

The local server only makes outbound calls. It feeds what it pulls through
its existing `GatewayHub::sync` — the relay is a store-and-forward for
`SyncRequest`/`SyncReply`, so node handling, health, confirmations and
command ids work unchanged.

### Gateway side of the relay: `POST /gateway/sync`

Header `X-Gateway-Key` = the competition ID; body `SyncRequest`; reply
`SyncReply` (`loc_gateway_core::sync`, unchanged on the wire).

- Valid IDs: 1–64 characters of `A-Za-z0-9._-`; anything else → 401. At most
  1000 distinct IDs; a new one beyond that → 401.
- Punches in the request are saved (SQLite) under (competition, gateway)
  before the reply; `stored` lists every seq of the request that is saved
  (including ones already saved: a resend after a lost reply is confirmed
  again without a second row). The same (gateway, seq) with different bytes
  is a new punch (the gateway's queue restarted) and is saved too.
- Over the caps (below) the relay doesn't save and doesn't confirm: the
  gateway keeps the punch and retries.
- Other frames are saved in a bounded per-competition buffer (newest 1000, 10
  minutes).
- The gateway's latest request (version, battery, queued count, `last_command`,
  `epoch`) is kept, and marked fresh.
- The rest of the reply (`commands`, `gateway`, `epoch`, `latest_command`,
  `unix_ms`, `utc_offset_s`) is the **outbox** the local server pushed for
  that gateway. The gateway-only commands are handed out once and removed.
  Before the local server has ever pushed one: no commands, the relay's
  clock, offset 0, its own epoch.

### Local server side: `POST /relay/pull` (1/s)

Header `X-Gateway-Key` = the local server's current competition ID. Body:
`{ confirm_punches: [item ids], confirm_frames: [item ids],
outbox: [{ gateway, commands, gateway_cmds, epoch, latest_command, unix_ms,
utc_offset_s }] }`. The relay deletes the confirmed items, stores the outbox
entries, and replies with up to 200 oldest unconfirmed punches and the not
yet delivered frames of this competition, grouped by gateway, with each
gateway's latest request (version, battery, queued, `last_command`, `epoch`)
**only when it synced since the last pull**.

The local server, per gateway in the reply: builds a `SyncRequest` and calls
`GatewayHub::sync` (with its own gateway key check bypassed for the relay
path); the hub's `stored` seqs → `confirm_punches`; its reply's
commands/gateway commands/epoch/clock → the next pull's `outbox`. Because
the hub is called only for gateways that synced, a gateway that goes silent
ages on the Gateways card and trips the Monitor rule. The hub's existing
in-flight/retry logic already prevents storing a punch twice when the same
relay punch is delivered again.

New loc-server settings: `LOC_RELAY_URL` (empty = off). The relay key is the
current competition ID (changes when the ID is switched on the page).

### Clearing

The competition ID is the key, so there is no admin key and **nothing lists
IDs** (a list would be a list of everyone's keys; no endpoint reveals an ID
other than the one it was called with).

- `GET /clear` — a small page: type a competition ID, it shows that ID's
  stored punches, how many are not yet fetched by the local server and its
  gateways' last sync, with a **Clear** button that asks to type the ID again.
- `POST /clear` (header `X-Gateway-Key` = the ID) — deletes that ID's punches,
  frames and outbox entries; the ID and its gateways keep working. Reply:
  how many punches were deleted.
- `GET /clear/status` (same header) — the counts the page shows.
- The local server's page gets a **Clear relay punches** button that calls
  `POST /clear` with its current competition ID.
- IDs with nothing stored and no sync for 30 days are forgotten.

### Limits (nothing can fill the disk)

Per competition ID: 20 000 stored punches, 1000 buffered frames. Total: 200 000
punches; 1000 IDs; request bodies ≤ 256 KB. At a cap the relay refuses to
confirm (gateways keep their punches).

### Storage

Only punches are durable: SQLite (`LOC_RELAY_DB`, default
`/var/lib/loc-relay/relay.db`, WAL journal, full sync, index on
(competition, item)), saved in one transaction per sync. Gateway health,
buffered frames and the command outbox are kept in memory: a sync without
punches does no disk work, and after a relay restart health reappears with
the gateways' next sync and unsent commands (60 s lifetime anyway) are
re-sent by the local server's next pull. Items have a monotonic `item_id`.

### Deploy

`scripts/deploy.py loc-relay <vps-host>`: builds the container image,
writes `/etc/loc-relay/env` and a Caddyfile from
`--set LOC_RELAY_DOMAIN=relay.example.org`, brings up `compose/loc-relay.yml`
(Caddy + loc-relay; Caddy owns 80/443, loc-relay listens on the internal
network only). Needs a domain pointing at the VPS and ports 80/443 open.

### Other changes

- Setup page: in internet mode the key field is labelled "Competition ID";
  the Gateways card on the local server shows `via relay`, and its page has
  the Clear relay punches button.
- Docs: protocol doc section "The relay", a how-to for the VPS.

### Error handling

- Relay down / unreachable: gateways keep punches (their queue), back off,
  and resume; the local server logs and retries each second.
- Local server down: punches wait on the relay up to the caps; commands
  can't be sent (obviously).
- Relay restart: no punch lost (SQLite); health and queued commands are
  rebuilt by the next syncs and pulls; gateways see the relay epoch change if
  no local server has pushed yet.
- Wrong/missing key → 401; malformed JSON → 400.

## Review Focus (for the plan)

1. A punch is never confirmed to a gateway before it is durably stored on the
   relay; a resend after a lost reply is stored once.
2. A punch is never deleted from the relay before the local server confirms it
   stored; a punch pulled twice reaches MeOS once.
3. Two competition IDs on one relay never see each other's punches,
   commands or gateway health.
4. Switching the competition ID on the local server does not pull the old
   ID's punches into the new competition.
5. Clearing one ID leaves others and the gateways' ability to sync intact,
   and no endpoint ever reveals another ID.
6. Caps: at a cap nothing is confirmed that was not saved.

## Left to the builder

Crate layout, HTTP library (tiny_http like loc-server, one thread per
request), exact table columns, the `/clear` page markup, container and
Caddyfile details, test structure.
