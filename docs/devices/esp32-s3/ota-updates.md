# Updating node firmware over Wi-Fi

Nodes can install new firmware over your home Wi-Fi when told to over LoRa:
publish a build on the base station, then press Update in lora-tui or on the
Radio page. How it works on the wire: the protocol doc,
"Firmware Updates over Wi-Fi". Design:
`docs/superpowers/specs/2026-12-05-ota-updates-design.md`.

## 1. Wi-Fi details (once)

Copy `esp32-node/ota.env.example` to `esp32-node/ota.env` (git-ignored) and
fill it in:

| Key | Meaning |
|---|---|
| `OTA_WIFI_SSID`, `OTA_WIFI_PASS` | your home network |
| `OTA_WIFI_SSID2`, `OTA_WIFI_PASS2` | optional second network, tried when the first fails |
| `OTA_BASE_URL` | where LoRa Online Control runs; default `http://lora-base-station.local:8080` (mDNS; nodes built before 0.5.0 use `:8082`, which the server still answers on). Use the Pi's IP if `.local` names don't resolve on your network |

The details are compiled into the firmware, so a later update can also
change them.

**Changing router or Wi-Fi password:** first publish a build with the *new*
network as `OTA_WIFI_SSID2` (keeping the current one as the first), update
all nodes, then switch the router. Afterwards make the new network the first
one. Otherwise the nodes can't reach the new network to fetch the build that
knows it, and need USB.

## 2. Flashing over USB (first time, and any later USB flash)

The OTA firmware uses a new flash layout (two app slots), so the first
install has to be over USB with the bootloader and partition table that come
with the build. Use the same command for **every** USB flash afterwards:
`--erase-parts otadata` clears the "which slot to boot" record, so the
node really boots what you just flashed instead of an image an earlier OTA
update put in the other slot.

Pick the board: `board-proto` for the diymore + RFM96 prototype,
`board-pcb-v1` for the custom PCB. A build without (or with both) stops with
an error, and a node only ever installs updates for its own board.

```bash
cd esp32-node
source ~/export-esp.sh
cargo build --release --features board-proto     # or board-pcb-v1
espflash flash --monitor \
  --bootloader target/xtensa-esp32s3-espidf/release/bootloader.bin \
  --partition-table partitions.csv \
  --erase-parts otadata \
  target/xtensa-esp32s3-espidf/release/esp32-node
```

The node's stored settings (address, LoRa mode, TX power) sit at the same
place in flash as before, so they should survive; if they don't, set them
again over LoRa or the config portal.

## 3. Publish a build

```bash
uv run scripts/deploy.py esp32-node lora-base-station
```

This builds the firmware for **both boards** (same version), makes the app
images, and copies `esp32-node-proto.*` and `esp32-node-pcb-v1.*` with their
version lines to `/var/lib/lora-online-control/firmware` on the Pi. the server's
page then shows "Node firmware (proto)" and "(pcb-v1)". The script refuses
without `OTA_WIFI_SSID` (nodes updated to such a build could only be updated
over USB again), refuses if either build fails or doesn't fit a slot, and
skips boards whose build is already published.

**The firmware contains your Wi-Fi password** (anyone with the file can
read it). The server therefore only hands it out while a node is updating
(requested within the last 5 minutes and not finished); the rest of the
time, including at competitions, `/firmware/…` answers 404. The file itself
stays on the Pi in `/var/lib/lora-online-control/firmware` — delete it there if the
Pi goes somewhere you don't trust.

Only a **newer** version installs (SemVer from the repo's `VERSION` file),
so bump `VERSION` before publishing a change — or tick "Reinstall even if not
newer" / use `force` to install the published build anyway (also the way to
roll back to an older one).

## 4. Update nodes

- **lora-tui:** select the node and press `u`, or type `/update 10`,
  `/update all` or `/update 10 force`; confirm with `y`.
- **Radio page:** "Update" on a node card, or "Update all nodes".

"Update all" sends the command to one node at a time: the next node gets it
once the previous one has acked (or given up), so their replies don't
collide on air. A node that finishes downloading while it still holds
punches delivers them first and restarts afterwards.

Each node's progress shows in its details: requested → acknowledged →
checking → downloading X → updated to X. Other outcomes: already up to date,
failed (reason), rolled back (the new firmware didn't start, the node runs
the old one again), no answer (old firmware or out of range).

A node with punches still waiting to be sent refuses (`failed (busy)`), even
when forced — try again once they're delivered.

## 5. Live test checklist

1. Flash an OTA build over USB (step 2), check it boots and heartbeats.
2. Bump `VERSION`, publish (step 3), update that node: expect checking →
   downloading → updated, and the new version in its card.
3. Update again without a new build: expect "already up to date".
4. Force-reinstall: expect downloading → updated.
5. Switch Wi-Fi off (or a wrong SSID build) and update: expect
   `failed (wifi)` and the node keeps running.
6. Send a test punch and update right away: expect `failed (busy)`.
7. "Update all" with two nodes.
