# Setting up a device from your phone, and running a gateway

Every ESP32 device — punch node or gateway — is set up from an Android phone
over Bluetooth. No cable, laptop or network needed.

## The setup page

`setup-page/` in the repo: a static page that talks to the device with Web
Bluetooth. Publish it once on HTTPS (Chrome only allows Bluetooth from HTTPS
pages) — e.g. GitLab Pages or Codeberg Pages, see `setup-page/README.md` —
open it in **Chrome on Android**, and add it to the home screen: after the
first visit it works offline, in the forest too. (iPhone: Safari can't; the
free Bluefy browser can.)

## Changing a device's settings

1. **Power the device on** (or restart it). For the next **2 minutes** it
   accepts Bluetooth; a pcb-v1 board shows `BT setup 1:45` counting down. It
   works normally meanwhile.
2. Open the setup page, press **Connect** and pick `LOC node 10` (or
   `LOC gateway 1`).
3. Change what you need, **Save to device**. It checks the values, saves
   them and restarts with them; errors are shown next to the fields.

What you can set:

- **Role:** punch node or gateway.
- **Node number** (its LoRa address) and, for a node, **which gateway it
  sends to** (default 1).
- Gateway: **server** — local (the LoRa Online Control server's address,
  default `http://lora-base-station.local:8080`, and the **gateway key**)
  or internet (the relay on your VPS: its address and the **competition ID**, which is the key — see `docs/relay.md`).
- **Wi-Fi:** up to two networks (nodes use it for firmware updates, gateways
  all the time).
- **Advanced — radio:** frequency, SF, bandwidth, coding rate, sync word, TX
  power. They must be the same on every node and gateway.

Passwords and keys show as `•••`; leave them so to keep them.

## A gateway

Set a device's role to **gateway**, give it a number (1, unless you replace
the Pi), the server's address and its gateway key (shown in
`/etc/loc-server/env` as `LOC_GATEWAY_KEY` on the Pi), and the Wi-Fi it
can use. It then:

- acks its nodes' punches and keeps them in PSRAM (up to 2000) until the
  server has them. **PSRAM is lost when the power drops**: punches it has
  acked but the server hasn't confirmed yet are gone after a power cut,
  brownout, crash or restart (an update, a settings change) — the nodes
  already deleted theirs when the ack arrived. Normally the server confirms
  within a second, so only what arrived while Wi-Fi or the server was down
  is at risk. Keep the gateway on stable power and check the server's
  gateway card ("punches waiting") before cutting its power;
- syncs with the server once a second over Wi-Fi;
- sends the beacon (nodes' clocks and "Base OK");
- shows `GW 1`, battery, `WiFi ok`, `Srv ok` and `Queue 3` on the OLED.

It appears on the server's Radio page as a gateway card (Update, Restart).

**One gateway at a time** on address 1: stop the Pi gateway
(`sudo podman stop loc-gateway`) before an ESP32 gateway takes over, or
give one of them another number and point its nodes there.

## Bench test

1. The Pi gateway first: deploy (`scripts/deploy.py all lora-base-station`),
   check the gateway card on the Radio page, punch with a node → the punch
   reaches MeOS; ask config and set SI clock through it.
2. Pull the network cable/Wi-Fi of the server for a minute while punching:
   the punches arrive when it's back (the card shows them waiting).
3. A prototype unit as gateway: set it up from the phone, stop the Pi
   gateway, repeat 1–2. (Punches waiting in it when its power is cut are
   lost; the Pi gateway keeps its queue on disk.)
4. Setup from the phone on a node: change its number, check it reports with
   the new one.
