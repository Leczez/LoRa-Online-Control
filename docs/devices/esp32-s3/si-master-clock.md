# SI master clock

A SportIdent master with a weak or dead backup battery loses its clock when
it's unpowered and stamps wrong punch times once it's connected to a node.
The node notices and warns; you set the clock with a command. The node never
changes the master's clock by itself.

Design: `docs/superpowers/specs/2026-12-08-si-master-clock-sync-design.md`.
Wire format: "SI Master Clock" in `docs/protocols/lora_online_control_protocol.md`.

## Where the right time comes from

The base station's beacon (every `LORA_BEACON_INTERVAL`, default 60 s)
carries its clock and time zone. A node sets its own clock from the first
beacon it hears after boot and keeps it in step with every later one. Until
then it is **not synced**: it reports no master offset and refuses to set a
master. So the base's clock must be right — the lora-server page shows it
with its time zone ("Clock" under Status, flagged if the zone differs from
your browser's); the Pi gets its time from NTP over Wi-Fi and its zone from
the host (`/etc/localtime`, mounted into the container).

## The warning

The node reads the master's clock (GET TIME) as soon as both a master is
connected and its own clock is synced — usually within a beacon interval of
power-on — retries every minute while it gets no answer, and checks it
against every punch the master sends. When it's more than
**2 minutes** off you see:

- competition monitor and lora-tui: "Node 10: SI master clock off by +3 h
  12 min — send Set SI clock";
- lora-server page and lora-tui details: "SI master clock off by …";
- pcb-v1 OLED: `SI   clock +3h12m`.

A master that doesn't understand GET TIME (old firmware, extended protocol
off) gives no offset and no warning — only the punch check.

## Setting it

- lora-tui: select the node, press `k`, confirm with `y` — or `/settime 10`,
  `/settime all`.
- lora-server page / competition monitor: "Set SI clock" on the node, or "Set
  SI clock on all nodes".

The result shows on the node: `ok` (the master now reads back within 2 s of
the node), `node clock not synced yet` (wait for a beacon — up to a minute
after boot), `no SI master connected`, `failed` (the master didn't take it or
didn't answer), `no answer` (the command never got through, or older
firmware).

Punches already stamped with the wrong time stay wrong; set the clock before
the start.

## Bench test (before the first event)

1. Base and node running, the node has heard a beacon (OLED "Base OK", or
   the node's heartbeats arrive).
2. In SI Config+, set a master's clock 3 hours wrong, then plug it into the
   node. Within a heartbeat interval the warning appears.
3. Send Set SI clock. Expect `ok`, the warning goes away with the next
   heartbeat, and SI Config+ shows the right time when you read the master
   again.
4. Punch the master with a card: the punch time on the base matches the wall
   clock.
5. The field case: set the master wrong again, power the node off, plug the
   master in, power the node on. The warning must appear within about a
   minute (one beacon interval), without any punch.
