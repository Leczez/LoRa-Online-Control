# The relay on the VPS

`loc-relay` lets a LoRa gateway that can't reach your local server (an ESP32
on 4G deep in the forest) get its punches to it. Gateways sync to the relay
over HTTPS; your local server pulls from it every second. Protocol and limits:
the "The relay" section of `docs/protocols/lora_online_control_protocol.md`.

The **competition ID is the key**: a gateway uses it as its key, the relay keeps
everything per ID, and your local server pulls with its current competition ID.
Any ID is accepted. Treat it like a password: for an event that matters use a
long unguessable one (`spring-cup-7f3a91c2e4b8`).

**Allowed characters** in a competition ID: letters `a-z A-Z`, the Swedish
letters `å ä ö Å Ä Ö`, digits, `.`, `_`, `-`; **no spaces**; 1-64 characters.
Upper and lower case are different IDs (`Vårcupen` is not `vårcupen`). Other
accented letters (é, ü) are refused.

## 1. What you need

- A VPS you can `ssh` into, with `podman` and `podman-compose` (the deploy
  script checks) and ports **80 and 443** free. With rootless Podman:
  `sudo sysctl net.ipv4.ip_unprivileged_port_start=80`.
- A **domain name** pointing at the VPS (an A record, e.g.
  `relay.yourdomain.org`). Caddy gets and renews the certificate itself; Let's
  Encrypt can't issue one for a bare IP address.
- On your computer: `cross` and `rsync`, as for the other deploys.

## 2. Deploy the relay

```bash
uv run scripts/deploy.py loc-relay my-vps --set LOC_RELAY_DOMAIN=relay.yourdomain.org
```

Add `--dry-run` to see the settings first. It builds the relay, writes
`/etc/loc-relay/env` and the Caddyfile, starts the relay and Caddy, waits for
both and asks for `https://relay.yourdomain.org/health` (the certificate can
take a minute). Deploy the relay **before** pointing the local server at it.

## 3. Point the local server at it

On the machine running `loc-server`, in `/etc/loc-server/env`:

```
LOC_RELAY_URL=https://relay.yourdomain.org
```

(`scripts/deploy.py loc-server <host> --set LOC_RELAY_URL=...`). The server then
pulls remote gateways' punches; their cards on the Gateways section say
"Via relay".

## 4. Set up a remote gateway

From your phone (Bluetooth setup, `docs/devices/esp32-s3/setup-and-gateway.md`):
role **Gateway**, server **Internet**, internet server URL
`https://relay.yourdomain.org`, **Competition ID** = the same competition ID the
local server uses, plus the Wi-Fi/4G network it can reach.

If you change the competition on the local server, set the new ID on each
remote gateway too: the relay keeps the old ID's punches until you clear them.

## Clearing punches

`https://relay.yourdomain.org/clear`: type a competition ID, see how many
punches the relay holds and how many your server hasn't fetched yet, type the
ID again and press Clear. The local server's page has the same as **Clear relay
punches**. Gateways keep working after a clear.

## If something is wrong

- `journalctl CONTAINER_NAME=loc-relay` and `CONTAINER_NAME=loc-relay-caddy` on
  the VPS (the second shows the certificate request).
- A gateway answered 401: the competition ID has a space or other character
  outside the allowed set (below; a space is the usual one), or the relay is at
  its limit of 1000 IDs.
- Punches wait on the relay while your local server is off: they are fetched
  when it is back (up to 20 000 per ID, for up to 30 days; older ones are
  dropped).
- The local server's page shows a red line under "Clear relay punches" when the
  relay can't be reached or the competition ID has characters the relay refuses
  (only letters a-z, `å ä ö Å Ä Ö`, digits, `.`, `_`, `-`, no spaces, at most
  64 characters): change the ID here and on
  the remote gateways.
- The relay has no rate limiting of its own. It is public: if it ever gets
  hammered, limit connections in front of it (Caddy or the VPS firewall).
