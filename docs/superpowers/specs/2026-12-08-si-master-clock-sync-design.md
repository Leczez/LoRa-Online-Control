# SI master clock sync from the base station — design

Date: 2026-12-08. Status: draft for approval.

## Intent

SportIdent master stations with a weak or dead backup battery lose their
clock when unpowered; connected to a node they start with a wrong time, so
every punch they stamp is wrong. The operator wants nodes to **set the SI
master's clock** to the correct time automatically, and a **warning when a
master's clock is out of sync** (also when setting it didn't work).

## Goals

1. Nodes keep a correct local clock, synced from the base station over LoRa
   (they have no battery-backed clock).
2. A node sets its SI master's clock when the master connects (and whenever
   the master turns out to be off), using the SI protocol.
3. A node detects a master clock that is off and reports it; lora-server,
   lora-tui, the page, the competition monitor and the OLED show a warning.

## Non-goals

- Replacing punch times on the node (rejected option 1/2) — punches stay as
  the master stamps them; fixing the master's clock fixes them at the source.
- Setting SI *control* stations in the forest (only the master attached to a
  node).
- Making the base station's own clock correct (NTP / the Pi 5 RTC); the page
  shows the base's time so the operator can check it.

## Anti-goals

- Writing a nonsense time into an SI master (a node that hasn't synced its
  own clock never sets the master).
- A warning that cries wolf (seconds-level jitter is not "out of sync").
- Breaking deployed nodes or older lora-servers (the BEACON stays parseable
  both ways; the new heartbeat field is skipped by older parsers by its
  length, as designed).

## Constraints

- ESP32 has no RTC battery: time is lost at every reboot; the node must
  resync from the base after boot (the beacon arrives at least every minute).
- SI autosend punches carry a 12-hour time; `sportident.rs` resolves AM/PM
  from the node's own clock (`now_seconds_of_day`, currently never set —
  documented as a known gap). A synced clock fixes that as a side effect.
- SI extended protocol commands (SPORTident PC Programmer's Guide):
  `0xF7` GET TIME (reply: station code + 7 time bytes) and `0xF6` SET TIME
  (7 bytes: year−2000, month, day, TD = day of week in bits 3–1 + PM flag in
  bit 0, seconds within the 12-hour half as 2 bytes big-endian, 1/256 s).
  Cross-checked against the open-source `sportident` npm package 2.0.3
  (`src/siProtocol.ts` `date2arr`/`arr2date`, `BaseSiStation.setTime`/
  `getTime`): same layout, day of week 0 = Sunday, and its test vectors
  (2000-01-01 00:00:00 → `00 01 01 0C 00 00 00`; 12:00:00 → `… 0D 00 00 00`;
  11:59:59.250 → `… 0C A8 BF 40`) become host tests here. The GET TIME reply
  carries 2 bytes before the time (the station code, as in every extended
  reply). Not yet checked against SportIdent's own manual or a real master.
- No SI master is available to test against here: the user tests on the
  bench first.
- At SF12 a 25-byte beacon takes ≈1.3 s on air (≈2 % of the base's airtime
  at 60 s).

## Approaches considered

1. Manual per-node switch to override punch times with node time.
2. Switch plus a warning when the master's time differs.
3. **Set the master's clock from the node's synced clock, plus a warning
   (chosen by the user).** Fixes punches at the source, also any card data
   the master writes; costs implementing two SI commands untested here.

## Design

### 1. Time in the beacon (lora-server → nodes)

- `BEACON <origin> <unix_s> <utc_offset_s>`: the base's Unix time and its
  local UTC offset (e.g. 3600 for CET, 7200 for CEST) when it sends.
  `BEACON <origin>` alone stays valid (time unknown). lora-server uses the
  system clock and its local zone (chrono `Local`).
- The page and lora-tui show the base station's own time and offset, so a
  wrong base clock is visible.

### 2. Node clock (esp32-node)

- On a BEACON with time: set the system clock to `unix_s` + the beacon's
  time on air (`Config::tx_airtime_us(len)`, i.e. end-of-packet), and keep
  `utc_offset_s` for local time; `synced = true`. Each later beacon re-sets
  it (keeps drift at bay).
- `now_seconds_of_day()` uses the synced local time — also fixing AM/PM
  resolution for autosend punches.
- Pure helpers (host-tested): beacon parse with/without time; local seconds
  of day from (unix, offset); SI date/time bytes from local time and back;
  offset between two times of day across midnight and the 12-hour wrap.

### 3. Setting the SI master's clock

- When the master connects (and the node is synced — otherwise wait until
  it is): `GET TIME` → offset to node local time. If |offset| > 2 s →
  `SET TIME` with the node's local time (rounded to 1/256 s), then
  `GET TIME` again to verify.
- When the node first becomes synced while a master is already connected:
  the same.
- After every autosend punch: offset between the punch's 12-hour time and
  the node's local time (mod 12 h). If > 120 s (master reset mid-event,
  power glitch): set the clock again as above (at most once a minute).
- All SI command failures are logged (persistent log too) and never stop
  punch reading.

### 4. Warning

- New heartbeat field **type 3 = SI master clock offset**, i16 seconds
  (clamped to ±32767), sent while the offset is known: after the last
  `GET TIME` verify or punch check. Absent = unknown (no master, node not
  synced). Old lora-servers skip it by its length.
- lora-server stores it per node, `/status.json` node `si_clock_offset_s`
  (additive). Shared problem rule (monitor-rules): |offset| > 120 s →
  warning "Node 10: SI master clock off by +3 h 12 min" (competition monitor,
  lora-tui status line); the node card / details pane show the offset.
- OLED (pcb-v1): the SI line reads `SI   clock +3h12m` instead of
  `SI   connected` while the offset is over 120 s.

### 5. Docs and version

Protocol doc: BEACON time, heartbeat field 3, the SI commands used. Node
docs: what the node does with the master's clock, how to check it on the
bench. Version stays 0.4.0 (not deployed yet).

## Testing

- Host tests: beacon parse (both forms), local-time conversion incl. DST
  offsets and midnight, SI time byte encoding/decoding (round trip, PM flag,
  day of week), offset across 12 h / midnight wrap, the "set if > 2 s" and
  "warn if > 120 s" decisions; `SiReader` sending GET/SET TIME against a
  fake transport (exact bytes incl. CRC) and parsing replies.
- lora-server: BEACON with time (format, offset), heartbeat field 3 parse,
  `si_clock_offset_s` in status, the problem rule threshold.
- Builds for both boards.
- Live (user, bench first): a master with a wrong clock → node sets it
  (check with SI Config+), warning appears then clears; pull the master's
  power mid-run → warning, then corrected.

## Left to the builder

- Exact retry/timeout for the SI commands; where in the SI reader thread
  the clock logic lives.
- How the synced time and offset are shared with the SI thread (atomics).

## Calls I made (for the user to check)

- Thresholds: set the master when off by > 2 s; warn when > 120 s.
- The master's clock is set automatically whenever the node is synced — no
  per-node off switch (can be added).
- Base time comes from the Pi's system clock; correctness of that clock is
  the operator's (shown on the page).
