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

### If a reverse proxy already uses ports 80 and 443 (your own VPS)

On the author's VPS the proxy is a Caddy under Podman on the **host network**
(it serves the calendar). Then the relay needs no private bridge address and no
firewall rule at all: it listens on `127.0.0.1:8081` (host network) and Caddy
forwards to it.

```bash
uv run scripts/deploy.py loc-relay my-vps \
  --set LOC_RELAY_DOMAIN=relay.yourdomain.org \
  --set LOC_RELAY_PROXY=existing --set LOC_RELAY_LISTEN=127.0.0.1:8081
```

Then add `relay.yourdomain.org { reverse_proxy 127.0.0.1:8081 }` to that
Caddyfile with the procedure below (use `podman exec <caddy> caddy reload ...`
instead of `docker exec`). Everything below describes the more general case of a
proxy in *Docker*, where the relay has to listen on the Docker bridge address.

### The same, with the proxy in Docker

The bundled Caddy can't start when something else (for example a Caddy in
Docker serving another site) already owns 80/443. Then the relay runs without
Caddy, under Podman, **on the host network and listening only on a private
address** that your existing proxy can reach, e.g. the host's address on the
proxy's Docker network (`docker network inspect <network>` shows its
gateway, such as `172.18.0.1`). A normally published Podman port would not work
here: Docker's firewall rules drop traffic forwarded from a Docker network into
a Podman one.

```bash
uv run scripts/deploy.py loc-relay my-vps \
  --set LOC_RELAY_DOMAIN=relay.yourdomain.org \
  --set LOC_RELAY_PROXY=existing --set LOC_RELAY_LISTEN=172.18.0.1:8081
```

The deploy starts only the relay (`compose/loc-relay-behind-proxy.yml`) and
checks it answers on that private address. **It does not touch your proxy or
your firewall**; it prints what is left to do:

1. **Add one site to your proxy.** For a Caddy whose Caddyfile is mounted into
   its container as a single file, overwrite the file in place (replacing it
   with a new file leaves the container looking at the old one):

   ```bash
   cd /opt/<your-proxy-stack>
   cp Caddyfile backups/Caddyfile.before-relay        # keep a copy
   cp Caddyfile /tmp/Caddyfile.new
   printf '\nrelay.yourdomain.org {\n\treverse_proxy 172.18.0.1:8081\n}\n' >> /tmp/Caddyfile.new
   docker run --rm -v /tmp/Caddyfile.new:/etc/caddy/Caddyfile:ro caddy:2 caddy validate --config /etc/caddy/Caddyfile
   cat /tmp/Caddyfile.new > Caddyfile                 # in place, same file
   docker exec <caddy-container> caddy reload --config /etc/caddy/Caddyfile
   ```

   Check your other sites answer before and after. Caddy keeps the running
   configuration if a reload fails. To undo: `cat backups/Caddyfile.before-relay > Caddyfile`
   and reload again. The DNS record for the relay's name must exist first, or
   Caddy can't get its certificate (other sites are unaffected).
2. **Let the proxy's network reach the relay** if `ufw` is on:
   `sudo ufw allow from 172.18.0.0/16 to 172.18.0.1 port 8081 proto tcp`.
3. **Check from the proxy's container:**
   `docker exec <caddy-container> wget -qO- http://172.18.0.1:8081/health` → `ok`.

If the proxy's Docker network is ever recreated with another address, change
`LOC_RELAY_LISTEN` and the Caddy line to match. After a reboot the relay keeps
retrying until Docker has created that network.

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
