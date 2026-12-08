# SI master clock: set by command, warn when out of sync — design

Date: 2026-12-08. Status: approved in conversation ("Sounds good", after
choosing option B and a binary beacon).

## Intent

SportIdent master stations with a weak or dead backup battery lose their
clock when unpowered; connected to a node they start with a wrong time, so
every punch they stamp is wrong. The operator wants to **set a master's
clock with a command** from the base station, and to be **warned when a
node notices its master's clock is out of sync**. The node never changes the
master's clock on its own.

## Goals

1. Nodes keep a correct local clock, synced in the background from the base
   station's beacon (they have no battery-backed clock).
2. `/settime <node|all>` (lora-tui), and buttons on the lora-server page and
   the competition monitor, make a node set its SI master's clock from that
   synced clock; the result comes back to the base.
3. A node that notices its master is out of sync warns the base; lora-server,
   lora-tui, the page, the competition monitor and the OLED show it.

## Non-goals

- Automatic correction of the master (user's choice: only by command).
- Replacing punch times on the node.
- Setting SI control stations in the forest.
- Making the base's own clock correct (NTP / the Pi 5 RTC); the page shows
  the base's time so the operator can check it.

## Anti-goals

- Writing a wrong time into a master (a node without a synced clock refuses
  `settime`).
- A warning that cries wolf (seconds-level jitter isn't "out of sync").
- Extra airtime: the beacon with time must not take longer on air than
  today's beacon.
- Breaking older lora-servers or nodes (they ignore the new binary beacon
  and skip the new heartbeat field by its length).

## Constraints

- ESP32 has no RTC battery: time is lost at every reboot; the beacon (every
  `LORA_BEACON_INTERVAL`, default 60 s) brings it back within a minute.
- SI autosend punches carry a 12-hour time; `sportident.rs` resolves AM/PM
  from the node's clock (`now_seconds_of_day`, today never set). A synced
  clock fixes that too.
- SI extended protocol: `0xF7` GET TIME (no data; reply = 2-byte station
  code + 7 time bytes) and `0xF6` SET TIME (7 bytes: year % 100, month, day,
  `(day_of_week << 1) | pm` with 0 = Sunday, seconds within the 12-hour half
  big-endian (2 bytes), 1/256 s). Cross-checked against the open-source
  `sportident` npm package 2.0.3 (`src/siProtocol.ts` `date2arr`/`arr2date`,
  `BaseSiStation.setTime`/`getTime`); its vectors 2000-01-01 00:00:00 →
  `00 01 01 0C 00 00 00`, 12:00:00 → `00 01 01 0D 00 00 00`, 11:59:59.250 →
  `00 01 01 0C A8 BF 40` become host tests. Not checked against SportIdent's
  manual or a real master: the user tests on the bench first.
- At SF12 a 6-byte binary beacon (plus the 2-byte sender prefix) takes the
  same 0.99 s on air as today's text `BEACON <origin>` (1.65 % of the base's
  airtime at 60 s); a text beacon with time would take 1.65 s.
- 0.4.0 isn't deployed yet, so the (unreleased) text BEACON can be replaced.

## Approaches considered

1. Manual per-node switch to override punch times with node time.
2. Switch plus a warning.
3. Node sets the master automatically, plus a warning.
4. **The master is set by the operator's command; the node only warns
   (chosen).** Node clock: (A) only from the command — no warnings after a
   reboot until the next command; **(B) from the beacon in the background
   (chosen)** — warnings work at any time; the master still only changes on
   command.

## Design

### 1. Binary beacon with time (lora-server → nodes)

- Frame `[0x04][unix_s: u32 BE][utc_offset: i8, in 15-minute units]`
  (tag 0x04 next to PUNCH 0x01, PACK 0x02, HB 0x03), sent every
  `LORA_BEACON_INTERVAL` s from the base's system clock and local zone
  (chrono `Local`; 3600 s = 4). Replaces the text `BEACON <origin>`; the
  sender's address is the radio prefix as for every frame. Logged as
  `TX 65535 BEACON 2026-12-08 21:04:05 +01:00`.
- The page and lora-tui status line show the base's own time.

### 2. Node clock

- On a beacon: set the system clock to `unix_s` + its time on air
  (`Config::tx_airtime_us(len)`); keep the offset for local time; mark the
  clock synced. Every beacon counts as hearing the base (`BaseLink`) as now.
- `now_seconds_of_day()` uses the synced local time (fixes AM/PM).

### 3. Setting the master by command

- New `Setting::SetSiClock`, wire `siclock=1`, apply-immediately: the node
  acks, then (SI thread) — not synced → result `notsynced`; no master →
  `nomaster`; else `SET TIME` from the node's local time, then `GET TIME`
  to verify → `ok <offset_s>` or `failed`.
- Result frame (node → base, text): `SICLOCK <origin> ok <offset_s>`,
  `SICLOCK <origin> notsynced|nomaster|failed`.
- lora-server: daemon command `SETTIME <addr|all>` (`all` one node at a
  time like UPDATE), route `POST /settime` (`addr` = node or `all`),
  lora-tui `/settime <node|all>` and key `k` on the selected node (y/n
  confirm), a "Set SI clock" button on node cards and "Set SI clock on all
  nodes" on the page and the competition monitor (forwarded like the test
  punch). Per-node state `si_clock_set {state: requested|acked|ok|
  notsynced|nomaster|failed|no_answer, offset_s, secs_ago}` in `/status.json`.

### 4. Warning

- The node measures the master's offset (vs its synced local time): with
  `GET TIME` when a master connects and again after a `settime`, and from
  every autosend punch (12-hour time, compared mod 12 h). It never sets the
  master on its own.
- Heartbeat field **type 3 = SI master clock offset**, i16 seconds (clamped
  ±32767), sent while known (synced node, master connected, measured).
- lora-server: per node `si_clock_offset_s` in `/status.json` (additive);
  shared problem rule: |offset| > 120 s → warning "Node 10: SI master clock
  off by +3 h 12 min — send Set SI clock" (competition monitor, lora-tui).
  Node card / details show the offset.
- OLED (pcb-v1): the SI line reads `SI   clock +3h12m` while over 120 s.

### 5. Docs and version

Protocol doc: binary beacon, `siclock=1`, `SICLOCK` frame, heartbeat field
3, the SI commands used. Node docs: the warning and how to set a master on
the bench. Version stays 0.4.0 (not deployed).

## Testing

- Host (node): binary beacon parse; local time from (unix, offset) incl.
  midnight; SI time bytes (the three vectors above, round trip); offset
  across midnight and the 12-hour wrap; the 120 s warning rule; `SiReader`
  GET/SET TIME against a fake transport (exact bytes incl. CRC, reply with
  station code); `siclock=1` parse; `SICLOCK` encode.
- lora-server: beacon encoding and its log line; `SICLOCK` parse;
  `SETTIME` command/route/state; heartbeat field 3; the problem rule;
  lora-tui command parse.
- Builds for both boards.
- Live (user, bench first): master with a wrong clock → warning appears;
  `/settime` → `ok`, warning clears, SI Config+ shows the right time.

## Left to the builder

- SI command timeouts/retries; where the clock logic sits in the SI thread
  and how it shares the synced time (atomics).
- Exact wording on the page / lora-tui.

## Calls I made (for the user to check)

- Warning threshold 120 s; offsets are always reported, the warning only
  above it.
- `settime` is refused without a synced node clock (never writes a guess).
- The node measures with GET TIME on connect and from punches; it does not
  poll the master periodically.
