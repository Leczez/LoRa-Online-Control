# pcb-v1 node board — firmware notes

The custom node board (`schematics/lora-esp32-s3-node`): ESP32-S3-WROOM-1-N8R2,
Ai-Thinker Ra-01S (SX1268), USB-C for the PC and the SI master, XT30 + JST-PH
to the power module (MAX17048 fuel gauge, TMP1075), Qwiic connector for an
OLED. Build with `--features board-pcb-v1` (see `ota-updates.md`). Code:
`esp32-node/src/board/pcb_v1.rs`, radio driver `sx126x/`. Design:
`docs/superpowers/specs/2026-12-06-pcb-board-support-design.md`.

**Written against the schematic and datasheets — not yet tested on a real
board.** Go through "First power-up" below with the first boards.

## Pin map

| Function | GPIO | Notes |
|---|---|---|
| LoRa SCK / MOSI / MISO / NSS | 12 / 11 / 13 / 10 | same as the prototype |
| LoRa RESET | 9 | same as the prototype |
| LoRa BUSY | 14 | SX1268 command handshake |
| LoRa DIO1 | 7 | wired, not used (IRQs are polled over SPI) |
| I2C SDA / SCL | 8 / 18 | 100 kHz; power module (J6) and OLED (J3) share it |
| VBUS_DET | 4 | high = something supplies USB VBUS (a PC) |
| VBUS_EN | 5 | high = TPS2051C powers the SI master |
| VBUS_FLT | 6 | low = overcurrent on the SI master's power |
| USB D− / D+ | 19 / 20 | native USB (PC device mode, SI master host mode) |
| UART0 TX / RX | 43 / 44 | J4, flashing and recovery |

The radio uses the same LoRa settings and on-air format as the SX1278
nodes and the base station (sync word 0x12 written as 0x1424 on the SX126x,
low-data-rate optimisation at SF11/SF12, CRC, explicit header), DIO2 drives
the module's RF switch, and the LDO regulator mode is used (works with or
without the DC-DC inductor).

## SI master power

- VBUS_EN is driven low first thing at boot.
- **PC on USB-C** (VBUS_DET high for 4 s at boot — leftover charge after a
  warm restart fades within ~3 s, so OTA restarts don't look like a PC): the
  node stays a USB device —
  serial console and flashing work — VBUS stays off and no SI master is read.
  Unplug the PC and restart the node for normal operation.
- **No PC**: VBUS_EN goes high (SI master powered), then USB host mode as on
  the prototype.
- **Overcurrent** (VBUS_FLT low): power off at once and retry a minute
  later, again after every further trip — but never while VBUS is present
  from elsewhere (a PC plugged in meanwhile); the node reports `si=0` while
  the power is off.

## Battery

Battery %, mV and temperature come from the power module over I2C:
MAX17048 at 0x36, TMP1075 at 0x48. The temperature goes out in heartbeats
(battery °C) next to the chip temperature. No power-module cable (or a power
bank instead of the module) = battery "unknown"; the node runs normally.

## OLED

An SSD1306 128×64 Qwiic module at 0x3C, if one answers at boot (otherwise
nothing changes). Five lines, redrawn when something changes, at most once a
second:

```
Node 10
Batt 83%            (Batt --  when unknown)
SI   connected      (SI   not connected / SI   clock +3h12m)
Base OK 12s         (Base lost 5m / Base not heard)
Sig -85 dBm         (Sig --)
```

"Base OK" = the base station's beacon (or any frame from it) heard within
3 minutes; "Sig" is how strongly this node hears the base. "SI   clock
+3h12m" = the SI master's clock is more than 2 minutes off (see
`si-master-clock.md`).

## First power-up checklist

1. Flash `board-pcb-v1` over USB (`ota-updates.md`, step 2) with the power
   module disconnected; the serial log should show `board pcb-v1`,
   `radio: SX1268 (Ra-01S)` and `PC on USB: staying in device mode`.
2. Measure: no voltage on the USB-C VBUS pin from the board's side.
3. Power from the power module (XT30 + JST-PH), PC unplugged, SI master
   plugged in: the SI master powers up, punches arrive at the base.
4. lora-tui / page: the node appears, heartbeats carry battery % and both
   temperatures; "Ask config" shows `board pcb-v1`.
5. The base hears the node and the node hears the base: with an OLED,
   "Base OK" and a dBm value within a minute.
6. TX power: compare the signal at the base with a prototype node at the
   same spot and setting (the SX1268's PA table was set from the
   datasheet).
7. Short the SI master's VBUS through a load above 0.5 A briefly (or trust
   the TPS2051C): the node logs an overcurrent and retries a minute later.
8. OTA: publish with `deploy.py esp32-node`, update the node, check it
   reports the new version.
