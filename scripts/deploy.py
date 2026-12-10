#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
"""Deploy the LoRa Online Control server (loc-server) and the Pi as a LoRa
gateway (loc-gateway) as podman-compose containers.

    scripts/deploy.py all lora-base-station          (server + Pi gateway on one Pi)
    scripts/deploy.py loc-server some-host           (the server alone, e.g. a mini PC)
    scripts/deploy.py loc-gateway lora-base-station --set LOC_GW_SERVER_URL=http://mini-pc:8080
    scripts/deploy.py all lora-base-station --set LOC_GW_POWER=10 --dry-run
    scripts/deploy.py esp32-node lora-base-station   (publish node firmware for OTA updates)

The server keeps the punches MeOS reads (/roc, /mip) and the Radio, MeOS
and Monitor pages; it hears LoRa only through gateways (since 0.6.0). The Pi
gateway owns the radio. compose/ and the image contexts are synced to
/opt/lora-online-control on the host; the containers run rootful under
podman-compose with `restart: always` (podman-restart.service brings them
back at boot).

Asks for the remote sudo password once, up front (or not at all if
passwordless sudo works), and reuses it for every privileged step over one
shared ssh connection. Before building anything it reads the env files
from the host (/etc/loc-server/env, /etc/loc-gateway/env), adds required
keys that are missing, applies --set overrides (LOC_* for the server,
LOC_GW_* for the gateway) and validates the result; nothing on the host
changes if validation fails. Both files get the same gateway key. After
starting the containers it waits for the server's web server and the
gateway's radio to come up and fails loudly if not.

Upgrading a 0.5.x host: the radio settings in /etc/loc-server/env move to
the new /etc/loc-gateway/env (LOC_SF → LOC_GW_SF, …), shown in the diff.

Upgrading a 0.4.x host (lora-server, roc-server and the competition monitor
as three containers): the env files are built from the three old ones
(/etc/lora-server/env, /etc/roc-server/env, /etc/dashboard/env), which are
kept, as are the old databases — the program imports them on its first
start. The old containers are removed once the new image is built. A setup
where those services ran on different hosts is refused (move by hand).

The binaries are cross-compiled here (via `cross`, podman by default — set
CROSS_CONTAINER_ENGINE=docker to override) and packed into a small image on
the host.

`esp32-node` builds the node firmware here for every board (needs the esp
toolchain: ~/export-esp.sh) and publishes one app image per board to the
host's /var/lib/loc-server/firmware, where the server gives it to
nodes that are told to update over Wi-Fi
(docs/devices/esp32-s3/ota-updates.md). Refuses without Wi-Fi details in
esp32-node/ota.env.

One-time migrations, done automatically when found: the old lora-server
systemd service is removed, and an old Docker roc-server is stopped with its
punch database copied into the podman volume (the Docker volume is kept).
"""

from __future__ import annotations

import argparse
import difflib
import getpass
import hashlib
import ipaddress
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
from collections.abc import Callable
from dataclasses import dataclass, field
from pathlib import Path

WORKSPACE_ROOT = Path(__file__).resolve().parent.parent

REMOTE_DIR = "/opt/lora-online-control"
NAME = "loc-server"
COMPOSE_FILE = "loc-server.yml"
TARGETS = ("loc-server", "loc-gateway", "loc-relay", "all")
# Everything is compiled on the deploying machine (cross); the host only gets
# the compose files and the runtime image context with the binaries.
IMAGE_CONTEXT = "loc-server/container"
SYNC_PATHS = ["compose", IMAGE_CONTEXT, "loc-gateway/container", "loc-relay/container"]
# The three 0.4.x containers this one replaces.
OLD_CONTAINERS = ("lora-server", "roc-server", "dashboard")
OLD_ENV_PATHS = {"lora-server": "/etc/lora-server/env", "roc-server": "/etc/roc-server/env",
                 "dashboard": "/etc/dashboard/env"}


@dataclass(frozen=True)
class Service:
    name: str               # container, image and compose service name
    package: str            # cargo package to cross-compile
    binaries: tuple[str, ...]
    context: str            # runtime image context (gets the binaries)
    inputs: tuple[str, ...]  # repo paths whose contents decide whether a rebuild is needed
    compose_file: str


SERVICES = {
    "loc-server": Service("loc-server", "loc-server", ("loc-server", "lora-tui"), "loc-server/container",
                          ("loc-server", "loc-gateway-core", "monitor-rules"), "loc-server.yml"),
    # The Pi with its wired radio as a LoRa gateway.
    "loc-gateway": Service("loc-gateway", "loc-gateway", ("loc-gateway",), "loc-gateway/container",
                           ("loc-gateway", "loc-gateway-core", "sx127x"), "loc-gateway.yml"),
    # The relay for the VPS (a different host: not part of `all`).
    "loc-relay": Service("loc-relay", "loc-relay", ("loc-relay",), "loc-relay/container",
                         ("loc-relay", "loc-gateway-core"), "loc-relay.yml"),
}
SERVICE = SERVICES["loc-server"]


def targets(what: str) -> list[str]:
    """The services a deploy target covers: `all` = the server and the Pi
    gateway (the relay is for the VPS, a different host)."""
    return ["loc-server", "loc-gateway"] if what == "all" else [what]
# Inputs every build shares (workspace manifest, lockfile, version, cross config).
COMMON_INPUTS = ("Cargo.toml", "Cargo.lock", "VERSION", "Cross.toml")
FINGERPRINT_LABEL = "lora-online-control.fingerprint"

# esp32-node OTA firmware (docs/superpowers/specs/2026-12-05-ota-updates-design.md).
OTA_ENV_PATH = WORKSPACE_ROOT / "esp32-node" / "ota.env"
FIRMWARE_DIR = "/var/lib/loc-server/firmware"   # LOC_FIRMWARE_DIR's default
FIRMWARE_SLOT_SIZE = 0x1F0000                       # one app slot in esp32-node/partitions.csv
ESP32_NODE_ELF = "esp32-node/target/xtensa-esp32s3-espidf/release/esp32-node"
# One OTA image per node board (esp32-node's board-* features).
NODE_BOARDS = ("proto", "pcb-v1")
LEGACY_LORA_UNIT = "/etc/systemd/system/lora-server.service"
LEGACY_LORA_ENV = "/etc/lora-cli/env"
PLACEHOLDER_COMPETITION_ID = "your-competition-id"

RUST_TARGETS = {
    "aarch64": "aarch64-unknown-linux-gnu",
    "armv7l": "armv7-unknown-linux-gnueabihf",
    "armhf": "armv7-unknown-linux-gnueabihf",
    "x86_64": "x86_64-unknown-linux-gnu",
}

LOC_ENV_TEMPLATE = """\
# LoRa Online Control server configuration, read by its container
# (compose/loc-server.yml). Change values with:
#   scripts/deploy.py all <host> --set KEY=VALUE   (validates them first)
# or edit here and run, from /opt/lora-online-control/compose:
#   sudo podman-compose -f loc-server.yml up -d --force-recreate
# The server's own address: the commander in the commands it sends.
LOC_ADDR=0
# How often nodes send a heartbeat (s); the pages judge them by it.
LOC_HEARTBEAT_INTERVAL=60
# The pages, /roc and /mip for MeOS, and node firmware updates. MeOS's Online
# Input points at http://<this host>:8080/roc.
LOC_LISTEN=0.0.0.0:8080
# The same on 0.4.x's port, for nodes whose firmware still updates from
# :8082 and an older lora-tui. Empty = off, once every node is updated.
LOC_LEGACY_LISTEN=0.0.0.0:8082
# Mandatory — the program refuses to start without it. Must equal MeOS's
# Online Input setting. Only the starting value: once the ID is changed on a
# page, the saved value wins and this is ignored.
LOC_COMPETITION_ID=your-competition-id
# What every LoRa gateway sends with its sync. Generated by deploy.py, which
# gives the Pi gateway (/etc/loc-gateway/env, LOC_GW_KEY) the same one.
LOC_GATEWAY_KEY=
# The relay on the VPS (docs/relay.md), e.g. https://relay.example.org: remote
# gateways sync to it and this server pulls their punches, with the competition
# ID as the key (letters, digits, . _ - only). Empty = no relay.
#LOC_RELAY_URL=
# Monitor limits in seconds (defaults shown), e.g.:
#LOC_MONITOR_NODE_WARN_SECS=150
#LOC_MONITOR_NODE_ALARM_SECS=300
"""

GW_ENV_TEMPLATE = """\
# loc-gateway configuration: the Pi with its wired radio as a LoRa gateway,
# read by its container (compose/loc-gateway.yml). Change values with:
#   scripts/deploy.py all <host> --set KEY=VALUE   (validates them first)
# This gateway's LoRa address: what the nodes send to (their dest).
LOC_GW_ADDR=1
# The LoRa Online Control server; 127.0.0.1 when it runs on this Pi.
LOC_GW_SERVER_URL=http://127.0.0.1:8080
# Must equal the server's LOC_GATEWAY_KEY (deploy.py keeps them equal).
LOC_GW_KEY=
LOC_GW_RESET_PIN=25
# SF12 trades bitrate for range (see docs/protocols/lora_online_control_protocol.md,
# "RF Parameters") — must match every node's own setting exactly: a mismatch
# means the nodes and the gateway simply never hear each other.
LOC_GW_SF=12
LOC_GW_BW_HZ=125000
LOC_GW_CR=5
# The only guard against cross-talk with another event running this same
# firmware nearby. 18 (0x12) is a very common LoRa default — change it for a
# real deployment, and make every node's sync word match exactly.
LOC_GW_SYNC_WORD=18
# In MHz, not Hz. 433.92 keeps a 125kHz signal inside the EU 433.05-434.79MHz band.
LOC_GW_FREQ=433.92
# dBm. 10 is the EU limit (10mW ERP) in the 433MHz band.
LOC_GW_POWER=10
# Seconds between beacons (nodes' clocks and "base reachable"); 0 = off.
LOC_GW_BEACON_INTERVAL=60
"""

# Copies an old Docker roc-server's punch database into the podman volume.
# Stops the old container first (docker stop: SIGTERM, then a grace period)
# so SQLite isn't copied mid-write. The Docker volume itself is left alone.
DOCKER_ROC_MIGRATION = """\
set -e
command -v docker >/dev/null 2>&1 || exit 0
old=$(docker ps -aq --filter label=com.docker.compose.project=roc-server)
if [ -n "$old" ]; then
    echo "Stopping the old Docker roc-server"
    docker stop $old >/dev/null
    docker rm $old >/dev/null
fi
vol=$(docker volume ls -q --filter label=com.docker.compose.project=roc-server | head -n 1)
if [ -n "$vol" ] && ! podman volume exists roc-server-data; then
    src=$(docker volume inspect -f '{{.Mountpoint}}' "$vol")
    podman volume create roc-server-data >/dev/null
    tar -C "$src" -cf - . | podman volume import roc-server-data -
    echo "MIGRATED $vol"
fi
"""

LEGACY_LORA_CLEANUP = f"""\
if [ -f {LEGACY_LORA_UNIT} ]; then
    echo "Replacing the old lora-server systemd service with the container"
    systemctl disable --now lora-server.service || true
    rm -f {LEGACY_LORA_UNIT}
    systemctl daemon-reload
fi
rm -f /usr/local/bin/lora-server
if systemctl list-unit-files lora-cli.service >/dev/null 2>&1; then
    echo "Removing the old lora-cli.service"
    systemctl disable --now lora-cli.service || true
    rm -f /etc/systemd/system/lora-cli.service
    systemctl daemon-reload
fi
rm -f /usr/local/bin/lora-cli
"""


SUPPORTED_BW_HZ = {7_800, 10_400, 15_600, 20_800, 31_250, 41_700, 62_500, 125_000, 250_000, 500_000}
EU_433_BAND = (433.05, 434.79)
EU_433_MAX_DBM = 10
LISTEN_RE = re.compile(r"^[^\s:]+:(\d{1,5})$")


class DeployError(Exception):
    pass


def info(msg: str) -> None:
    print(f"==> {msg}", flush=True)


def warn(msg: str) -> None:
    print(f"warning: {msg}", file=sys.stderr, flush=True)


# ── Env file handling (pure functions, see scripts/test_deploy.py) ──────────

ENV_LINE = re.compile(r"^([A-Z_][A-Z0-9_]*)=(.*)$")


def parse_env(text: str) -> dict[str, str]:
    """KEY=VALUE lines only; comments (including commented-out keys) ignored."""
    values: dict[str, str] = {}
    for line in text.splitlines():
        m = ENV_LINE.match(line.strip())
        if m:
            values[m[1]] = m[2]
    return values


def update_env(text: str, updates: dict[str, str]) -> str:
    """Rewrites existing KEY= lines in place (keeping comments and order) and
    appends keys that weren't there yet."""
    lines = text.splitlines()
    remaining = dict(updates)
    for i, line in enumerate(lines):
        m = ENV_LINE.match(line.strip())
        if m and m[1] in remaining:
            lines[i] = f"{m[1]}={remaining.pop(m[1])}"
    if remaining:
        lines.append("# Added by scripts/deploy.py")
        lines.extend(f"{k}={v}" for k, v in remaining.items())
    return "\n".join(lines) + "\n"


def _check_competition_id(values: dict[str, str], key: str, errors: list[str]) -> None:
    if values.get(key, "") in ("", PLACEHOLDER_COMPETITION_ID):
        errors.append(f"{key} must be set to a real value (e.g. --set {key}=spring-cup)")


def _check_listen(values: dict[str, str], key: str, errors: list[str], *, may_be_empty: bool) -> None:
    listen = values.get(key)
    if listen is None or (may_be_empty and listen.strip() == ""):
        return
    m = LISTEN_RE.match(listen)
    if not m or not 1 <= int(m[1]) <= 65535:
        errors.append(f"{key}={listen} should be address:port, e.g. 0.0.0.0:8080")


def _integer(values: dict[str, str], key: str, lo: int, hi: int, errors: list[str]) -> int | None:
    raw = values.get(key)
    if raw is None:
        errors.append(f"{key} is missing")
        return None
    try:
        value = int(raw)
    except ValueError:
        errors.append(f"{key}={raw} is not a whole number")
        return None
    if not lo <= value <= hi:
        errors.append(f"{key}={raw} is out of range ({lo}-{hi})")
        return None
    return value


def validate_loc_env(values: dict[str, str]) -> tuple[list[str], list[str]]:
    """The server's settings. Returns (errors, warnings)."""
    errors: list[str] = []
    _integer(values, "LOC_ADDR", 0, 65535, errors)
    _integer(values, "LOC_HEARTBEAT_INTERVAL", 0, 86_400, errors)
    _check_listen(values, "LOC_LISTEN", errors, may_be_empty=False)
    _check_listen(values, "LOC_LEGACY_LISTEN", errors, may_be_empty=True)
    _check_competition_id(values, "LOC_COMPETITION_ID", errors)
    if not values.get("LOC_GATEWAY_KEY", "").strip():
        errors.append("LOC_GATEWAY_KEY is empty — deploy.py generates one")
    relay_url = values.get("LOC_RELAY_URL", "").strip()
    if relay_url and not relay_url.startswith(("http://", "https://")):
        errors.append(f"LOC_RELAY_URL={relay_url} should be an http(s):// URL, e.g. https://relay.example.org")
    return errors, []


def validate_gw_env(values: dict[str, str]) -> tuple[list[str], list[str]]:
    """The Pi gateway's settings (its radio). Returns (errors, warnings)."""
    errors: list[str] = []
    warnings: list[str] = []
    p = "LOC_GW_"
    _integer(values, p + "RESET_PIN", 0, 27, errors)
    _integer(values, p + "SF", 7, 12, errors)
    _integer(values, p + "CR", 5, 8, errors)
    _integer(values, p + "SYNC_WORD", 0, 255, errors)
    _integer(values, p + "ADDR", 1, 65534, errors)
    _integer(values, p + "BEACON_INTERVAL", 0, 86_400, errors)
    power = _integer(values, p + "POWER", 2, 20, errors)

    bw_hz = _integer(values, p + "BW_HZ", 1, 1_000_000, errors)
    if bw_hz is not None and bw_hz not in SUPPORTED_BW_HZ:
        errors.append(f"{p}BW_HZ={bw_hz} is not a supported bandwidth ({', '.join(map(str, sorted(SUPPORTED_BW_HZ)))})")
        bw_hz = None

    freq = None
    raw_freq = values.get(p + "FREQ")
    if raw_freq is None:
        errors.append(f"{p}FREQ is missing")
    else:
        try:
            freq = float(raw_freq)
        except ValueError:
            errors.append(f"{p}FREQ={raw_freq} is not a number")
        else:
            if freq >= 100_000:
                errors.append(f"{p}FREQ={raw_freq} looks like Hz — it's in MHz, e.g. {p}FREQ={freq / 1e6:g}")
                freq = None
            elif not (410 <= freq <= 493 or 850 <= freq <= 930):
                errors.append(f"{p}FREQ={raw_freq} MHz is outside the radio's bands (410-493 or 850-930)")
                freq = None

    if freq is not None and 430 <= freq <= 440:
        lo_band, hi_band = EU_433_BAND
        if bw_hz is not None:
            half_mhz = bw_hz / 2e6
            if freq - half_mhz < lo_band or freq + half_mhz > hi_band:
                warnings.append(
                    f"a {bw_hz / 1000:g}kHz signal at {freq:g}MHz extends outside the EU "
                    f"{lo_band}-{hi_band}MHz band"
                )
        if power is not None and power > EU_433_MAX_DBM:
            warnings.append(f"{p}POWER={power}dBm is over the EU {EU_433_MAX_DBM}dBm limit in the 433MHz band")

    url = values.get(p + "SERVER_URL", "")
    if not url.startswith(("http://", "https://")):
        errors.append(f"{p}SERVER_URL={url} should be an http:// URL, e.g. http://127.0.0.1:8080")
    if not values.get(p + "KEY", "").strip():
        errors.append(f"{p}KEY is empty — deploy.py sets it to the server's LOC_GATEWAY_KEY")
    return errors, warnings


@dataclass(frozen=True)
class EnvSpec:
    path: str
    template: str
    # Keys that get the template's default when missing: the radio settings
    # are spelled out rather than left to defaults.
    required: tuple[str, ...]
    validate: Callable[[dict[str, str]], tuple[list[str], list[str]]]


LOC_ENV = EnvSpec(
    "/etc/loc-server/env", LOC_ENV_TEMPLATE,
    ("LOC_ADDR", "LOC_HEARTBEAT_INTERVAL", "LOC_LISTEN", "LOC_LEGACY_LISTEN"),
    validate_loc_env,
)
GW_ENV = EnvSpec(
    "/etc/loc-gateway/env", GW_ENV_TEMPLATE,
    ("LOC_GW_ADDR", "LOC_GW_SERVER_URL", "LOC_GW_RESET_PIN", "LOC_GW_SF", "LOC_GW_BW_HZ", "LOC_GW_CR",
     "LOC_GW_SYNC_WORD", "LOC_GW_FREQ", "LOC_GW_POWER", "LOC_GW_BEACON_INTERVAL"),
    validate_gw_env,
)
ENV_SPECS = {"loc-server": LOC_ENV, "loc-gateway": GW_ENV}

# ---- the relay (loc-relay, on the VPS) ---------------------------------------
PLACEHOLDER_RELAY_DOMAIN = "relay.example.org"
RELAY_ENV_TEMPLATE = f"""\
# loc-relay settings, written by scripts/deploy.py.
# The domain Caddy gets a certificate for; its DNS must point at this host
# and ports 80/443 must be reachable.
LOC_RELAY_DOMAIN={PLACEHOLDER_RELAY_DOMAIN}
# bundled = Caddy comes with the relay (compose/loc-relay.yml, needs ports 80/443);
# existing = a reverse proxy you already run forwards to the relay
# (compose/loc-relay-behind-proxy.yml): then LOC_RELAY_LISTEN must be a private
# address that proxy can reach, e.g. 172.18.0.1:8081.
LOC_RELAY_PROXY=bundled
# Where the relay listens (bundled: inside the compose network, Caddy proxies to it).
LOC_RELAY_LISTEN=0.0.0.0:8081
# Punches not yet fetched by a local server.
LOC_RELAY_DB=/var/lib/loc-relay/relay.db
"""
DOMAIN_RE = re.compile(r"^(?=.{1,253}$)([A-Za-z0-9]([A-Za-z0-9-]{0,61}[A-Za-z0-9])?\.)+[A-Za-z]{2,63}$")


def validate_relay_env(values: dict[str, str]) -> tuple[list[str], list[str]]:
    """The relay's settings. Returns (errors, warnings)."""
    errors: list[str] = []
    domain = values.get("LOC_RELAY_DOMAIN", "")
    if domain in ("", PLACEHOLDER_RELAY_DOMAIN):
        errors.append("LOC_RELAY_DOMAIN must be set to your relay's domain (e.g. --set LOC_RELAY_DOMAIN=relay.yourdomain.org)")
    elif not DOMAIN_RE.match(domain):
        errors.append(f"LOC_RELAY_DOMAIN={domain} isn't a domain name (no https://, port or path; Let's Encrypt can't "
                      "issue certificates for bare IP addresses)")
    _check_listen(values, "LOC_RELAY_LISTEN", errors, may_be_empty=False)
    proxy = values.get("LOC_RELAY_PROXY", "bundled")
    if proxy not in ("bundled", "existing"):
        errors.append(f"LOC_RELAY_PROXY={proxy} must be bundled or existing")
    elif proxy == "existing":
        # Plain HTTP: only ever on a private address the existing proxy can reach.
        host, _, port = values.get("LOC_RELAY_LISTEN", "").rpartition(":")
        try:
            addr = ipaddress.ip_address(host)
            private = addr.version == 4 and (addr.is_private or addr.is_loopback) and not addr.is_unspecified
            port_ok = port.isdigit() and 0 < int(port) < 65536
        except ValueError:
            private = port_ok = False
        if not (private and port_ok):
            errors.append(f"LOC_RELAY_LISTEN={values.get('LOC_RELAY_LISTEN', '')} must be a private address and port "
                          "(e.g. 172.18.0.1:8081) when LOC_RELAY_PROXY=existing: the relay speaks plain HTTP there")
    if not values.get("LOC_RELAY_DB", "").startswith("/"):
        errors.append("LOC_RELAY_DB must be an absolute path")
    return errors, []


def relay_compose_file(values: dict[str, str]) -> str:
    """The compose file for the relay's proxy mode."""
    return "loc-relay-behind-proxy.yml" if values.get("LOC_RELAY_PROXY", "bundled") == "existing" else "loc-relay.yml"


def relay_caddy_block(domain: str, upstream: str) -> str:
    """The site block an existing Caddy needs to forward the relay's hostname."""
    return f"{domain} {{\n\treverse_proxy {upstream}\n}}\n"


RELAY_ENV = EnvSpec(
    "/etc/loc-relay/env", RELAY_ENV_TEMPLATE,
    ("LOC_RELAY_DOMAIN", "LOC_RELAY_LISTEN", "LOC_RELAY_DB", "LOC_RELAY_PROXY"),
    validate_relay_env,
)


def split_relay_sets(sets: list[str]) -> tuple[dict[str, str], list[str]]:
    """--set items: (the LOC_RELAY_* ones as a dict, the rest untouched)."""
    relay: dict[str, str] = {}
    rest: list[str] = []
    for item in sets:
        key, sep, value = item.partition("=")
        if sep and key in RELAY_ENV.required:
            if not ENV_LINE.match(f"{key}={value}"):
                raise DeployError(f"--set {item!r}: expected KEY=VALUE")
            relay[key] = value
        else:
            rest.append(item)
    return relay, rest


def check_relay_sets(what: str, relay_sets: dict[str, str], rest: list[str]) -> None:
    if relay_sets and what != "loc-relay":
        raise DeployError("--set LOC_RELAY_*: that's the relay's setting, which this deploy doesn't include "
                          "(deploy the relay with `deploy.py loc-relay <vps-host>`)")
    if rest and what == "loc-relay":
        raise DeployError(f"--set {rest[0]}: not a relay setting; the loc-relay target only takes LOC_RELAY_*")


@dataclass
class EnvPlan:
    spec: EnvSpec
    existing: str | None
    new_text: str
    changed: bool
    created: bool
    added_keys: list[str] = field(default_factory=list)
    errors: list[str] = field(default_factory=list)
    warnings: list[str] = field(default_factory=list)

    @property
    def values(self) -> dict[str, str]:
        return parse_env(self.new_text)


def parse_sets(sets: list[str]) -> tuple[dict[str, str], dict[str, str]]:
    """--set KEY=VALUE, split into (server, gateway): LOC_GW_* is the Pi
    gateway's, other LOC_* the server's."""
    server: dict[str, str] = {}
    gateway: dict[str, str] = {}
    for item in sets:
        key, sep, value = item.partition("=")
        if not sep or not ENV_LINE.match(f"{key}={value}"):
            raise DeployError(f"--set {item!r}: expected KEY=VALUE")
        if not key.startswith("LOC_"):
            raise DeployError(f"--set {key}: only LOC_* settings can be set (0.5.0 renamed LORA_*, ROC_SERVER_* "
                              f"and DASHBOARD_* to LOC_*)")
        moved = key.removeprefix("LOC_")
        if moved in RADIO_KEYS:
            raise DeployError(f"--set {key}: the radio is the gateway's since 0.6.0 — use LOC_GW_{moved}")
        (gateway if key.startswith("LOC_GW_") else server)[key] = value
    return server, gateway


# The radio settings that moved from the server to the Pi gateway in 0.6.0.
RADIO_KEYS = ("RESET_PIN", "DIO0_PIN", "SF", "BW_HZ", "CR", "SYNC_WORD", "FREQ", "POWER", "BEACON_INTERVAL")


def remove_env_keys(text: str, keys: set[str]) -> str:
    """Drops KEY= lines (comments kept)."""
    kept = [l for l in text.splitlines() if not ((m := ENV_LINE.match(l.strip())) and m[1] in keys)]
    return "\n".join(kept) + "\n"


def split_radio_settings(server_text: str) -> tuple[str, dict[str, str]]:
    """A 0.5.x server env: (it without the radio settings, those settings
    under their gateway names)."""
    values = parse_env(server_text)
    moved = {f"LOC_GW_{k}": values[f"LOC_{k}"] for k in RADIO_KEYS if f"LOC_{k}" in values}
    return remove_env_keys(server_text, {f"LOC_{k}" for k in RADIO_KEYS}), moved


def gateway_keys(server_key: str | None, gateway_key: str | None) -> tuple[str, str]:
    """(server's LOC_GATEWAY_KEY, gateway's LOC_GW_KEY): the server's wins,
    else the gateway's, else a new random one — always equal."""
    import secrets
    key = (server_key or "").strip() or (gateway_key or "").strip() or secrets.token_hex(16)
    return key, key


def plan_envs(services: list[str], existing: dict[str, str | None], old_04: dict[str, str | None],
              server_sets: dict[str, str], gw_sets: dict[str, str]) -> dict[str, EnvPlan]:
    """What each deployed service's env file should become. `existing` has
    the host's current files (both, even when deploying one: the gateway's
    key comes from the server's); `old_04` the 0.4.x files when the server
    has none yet. Radio settings in a 0.5.x/0.4.x server file move to the
    gateway's; both files get the same gateway key."""
    server_text = existing.get("loc-server")
    # A host from before 0.6.0 (a server env without a gateway key, or only the
    # 0.4.x files) has its server holding the radio. Upgrading just one of the
    # two would lose the radio settings (server only) or leave two processes
    # on the radio (gateway only).
    pre_06 = (server_text is not None and "LOC_GATEWAY_KEY" not in parse_env(server_text)) or (
        server_text is None and any(v is not None for v in old_04.values()))
    if pre_06 and not {"loc-server", "loc-gateway"} <= set(services):
        raise DeployError(
            "this host still runs the pre-0.6.0 server, which holds the radio: upgrade both services "
            "together (deploy.py all <host>) so the radio settings move to the gateway")
    server_seed: dict[str, str] = {}
    gw_seed: dict[str, str] = {}
    if server_text is None and any(v is not None for v in old_04.values()):
        migrated = migrate_env(old_04.get("lora-server"), old_04.get("roc-server"), old_04.get("dashboard"))
        migrated, gw_seed = split_radio_settings(migrated)
        server_seed = parse_env(migrated)
    elif server_text is not None:
        server_text, gw_seed = split_radio_settings(server_text)
    gw_text = existing.get("loc-gateway")
    server_key = parse_env(server_text or "").get("LOC_GATEWAY_KEY") or server_seed.get("LOC_GATEWAY_KEY")
    key, _ = gateway_keys(server_key, parse_env(gw_text or "").get("LOC_GW_KEY"))
    plans: dict[str, EnvPlan] = {}
    if "loc-server" in services:
        sets = dict(server_sets)
        if not (server_key or "").strip():
            sets.setdefault("LOC_GATEWAY_KEY", key)
        plan = plan_env(LOC_ENV, server_text, sets, server_seed)
        # Shown and compared against the file as it is on the host, so the
        # radio settings moving out show up in the diff.
        if existing.get("loc-server") is not None:
            plan.existing = existing["loc-server"]
            plan.changed = plan.new_text != existing["loc-server"]
        plans["loc-server"] = plan
    if "loc-gateway" in services:
        sets = dict(gw_sets)
        if parse_env(gw_text or "").get("LOC_GW_KEY") != key:
            sets["LOC_GW_KEY"] = key
        plans["loc-gateway"] = plan_env(GW_ENV, gw_text, sets, gw_seed if gw_text is None else None)
    return plans


def plan_env(spec: EnvSpec, existing: str | None, sets: dict[str, str],
             seed: dict[str, str] | None = None) -> EnvPlan:
    """What `spec.path` should become. `existing` is None when the host has no
    env file yet: the template is used, with `seed` values filled in."""
    created = existing is None
    base = spec.template if created else existing
    if created and seed:
        base = update_env(base, seed)
    present = parse_env(base)
    defaults = parse_env(spec.template)
    added = [k for k in spec.required if k not in present and k not in sets]
    updates = {k: defaults[k] for k in added}
    updates.update({k: v for k, v in sets.items() if present.get(k) != v})
    new_text = update_env(base, updates) if updates else base
    errors, warnings = spec.validate(parse_env(new_text))
    return EnvPlan(spec, existing, new_text, created or new_text != existing, created, added, errors, warnings)


# 0.4.x setting → LOC_ setting; mirrors loc-server/src/legacy_env.rs
# (which reads the old names at run time during 0.5.x). First match wins, so
# roc-server's competition ID (what MeOS used) beats lora-server's.
_SAME = ("RESET_PIN", "DIO0_PIN", "SF", "BW_HZ", "CR", "SYNC_WORD", "FREQ", "ADDR", "POWER",
         "HEARTBEAT_INTERVAL", "EXPECTED_NODES", "TEST_CARD_ID", "BEACON_INTERVAL")
_MONITOR = ("NODE_WARN_SECS", "NODE_ALARM_SECS", "NEVER_HEARD_GRACE_SECS", "MEOS_POLL_WARN_SECS",
            "MEOS_POLL_ALARM_SECS", "REJECT_WINDOW_SECS", "UNFETCHED_WARN_SECS", "UNFETCHED_ALARM_SECS",
            "BASE_TEMP_WARN_C", "BASE_TEMP_ALARM_C", "CHIP_TEMP_WARN_C", "CHIP_TEMP_ALARM_C",
            "BATTERY_TEMP_WARN_C", "BATTERY_TEMP_ALARM_C")
LEGACY_NAMES: dict[str, tuple[str, ...]] = {
    **{f"LOC_{n}": (f"LORA_{n}",) for n in _SAME},
    "LOC_COMPETITION_ID": ("ROC_SERVER_COMPETITION_ID", "LORA_COMPETITION_ID"),
    "LOC_LISTEN": ("ROC_SERVER_LISTEN",),
    "LOC_LEGACY_LISTEN": ("LORA_WEB_LISTEN",),
    **{f"LOC_MONITOR_{n}": (f"DASHBOARD_{n}",) for n in _MONITOR},
}


def migrate_env(lora: str | None, roc: str | None, dashboard: str | None) -> str:
    """The new env file for a host that ran 0.4.x: the template with every
    setting the old files had, under its LOC_ name. Settings that only
    existed for three programs (push, health checks, relaying, LORA_DEST,
    the URLs between them) are dropped."""
    old = {**parse_env(dashboard or ""), **parse_env(lora or ""), **parse_env(roc or "")}
    values: dict[str, str] = {}
    for new, names in LEGACY_NAMES.items():
        for name in names:
            if name in old and old[name] != PLACEHOLDER_COMPETITION_ID:
                values[new] = old[name]
                break
    return update_env(LOC_ENV_TEMPLATE, values)


_LOCAL_HOSTS = ("127.0.0.1", "localhost", "[::1]")
_CROSS_HOST_URLS = ("LORA_PUSH_TO", "LORA_ROC_HEALTH_URL", "ROC_SERVER_LORA_HEALTH_URL",
                    "DASHBOARD_LORA_URL", "DASHBOARD_ROC_URL")


def split_host_error(lora: str | None, roc: str | None, dashboard: str | None) -> str | None:
    """0.4.x services that talked to another machine: the upgrade only
    handles all three on this host, so say what to move by hand."""
    values = {**parse_env(lora or ""), **parse_env(roc or ""), **parse_env(dashboard or "")}
    for key in _CROSS_HOST_URLS:
        url = values.get(key, "")
        host = re.sub(r"^https?://", "", url).split("/")[0].rsplit(":", 1)[0]
        if url and host not in _LOCAL_HOSTS:
            return (f"{key}={url} points at {host}: this host ran 0.4.x services split across machines, which "
                    f"the upgrade doesn't handle. Run the LoRa Online Control server on the base station only: copy "
                    f"roc-server's database (podman volume roc-server-data) there first, then deploy")
    return None


def listen_port(values: dict[str, str], default: int = 8080, key: str = "LOC_LISTEN") -> int:
    m = LISTEN_RE.match(values.get(key, ""))
    return int(m[1]) if m else default


# ── Remote access ───────────────────────────────────────────────────────────


class Remote:
    """ssh/scp/rsync to one host over a single shared connection (OpenSSH
    ControlMaster), so the many small steps below cost one handshake."""

    def __init__(self, host: str):
        self.host = host
        self._control_dir = tempfile.mkdtemp(prefix="lora-deploy-")
        self.ssh_opts = [
            "-o", "ControlMaster=auto",
            "-o", f"ControlPath={self._control_dir}/%C",
            "-o", "ControlPersist=300",
        ]
        self.password: str | None = None

    def close(self) -> None:
        subprocess.run(["ssh", *self.ssh_opts, "-O", "exit", self.host], capture_output=True, check=False)
        shutil.rmtree(self._control_dir, ignore_errors=True)

    def run(self, command: str, *, input: str | None = None, check: bool = True,
            stream: bool = False) -> subprocess.CompletedProcess[str]:
        result = subprocess.run(
            ["ssh", *self.ssh_opts, self.host, command],
            input=input if input is not None else "",
            text=True,
            capture_output=not stream,
            check=False,
        )
        if check and result.returncode != 0:
            detail = (result.stderr or "").strip() if not stream else ""
            raise DeployError(f"on {self.host}: `{command[:200]}` failed (exit {result.returncode}){': ' + detail if detail else ''}")
        return result

    def copy(self, local: Path | str, remote_path: str) -> None:
        result = subprocess.run(["scp", "-q", *self.ssh_opts, str(local), f"{self.host}:{remote_path}"],
                                capture_output=True, text=True, check=False)
        if result.returncode != 0:
            raise DeployError(f"copying {local} to {self.host}:{remote_path} failed: {result.stderr.strip()}")

    def write_file(self, content: str, remote_path: str) -> None:
        with tempfile.NamedTemporaryFile("w", delete=False) as f:
            f.write(content)
            local = f.name
        try:
            self.copy(local, remote_path)
        finally:
            os.unlink(local)

    def authenticate_sudo(self) -> None:
        """Asks for the password once, if sudo needs one at all."""
        if self.run("sudo -n true", check=False).returncode == 0:
            return
        for _ in range(3):
            password = getpass.getpass(f"[sudo] password on {self.host}: ")
            if self.run("sudo -k -S -p '' true", input=password + "\n", check=False).returncode == 0:
                self.password = password
                return
            print("Sorry, try again.", file=sys.stderr)
        raise DeployError(f"sudo authentication on {self.host} failed")

    def sudo(self, script: str, *, stream: bool = False, check: bool = True) -> subprocess.CompletedProcess[str]:
        """Runs `script` with bash as root. -k forces sudo to read the
        password every time, so the password line never leaks through to the
        command's own stdin."""
        if self.password is None:
            return self.run(f"sudo -n bash -c {shlex.quote(script)}", stream=stream, check=check)
        return self.run(f"sudo -k -S -p '' bash -c {shlex.quote(script)}",
                        input=self.password + "\n", stream=stream, check=check)


# ── Deploy steps ────────────────────────────────────────────────────────────


def git_sha() -> str:
    result = subprocess.run(["git", "describe", "--always", "--dirty=.dirty", "--abbrev=8"],
                            cwd=WORKSPACE_ROOT, capture_output=True, text=True, check=False)
    return result.stdout.strip() if result.returncode == 0 else "unknown"


def read_version() -> str:
    return (WORKSPACE_ROOT / "VERSION").read_text().strip()


def firmware_version_line(version: str, image: bytes, board: str) -> str:
    """The line lora-server serves to nodes: `<version> <size> <sha256-hex> <board>`."""
    return f"{version} {len(image)} {hashlib.sha256(image).hexdigest()} {board}\n"


def check_ota_env(text: str | None) -> list[str]:
    """Errors that make a firmware build unfit to publish: without Wi-Fi
    details, nodes updated to it could never update over Wi-Fi again."""
    if text is None:
        return [f"{OTA_ENV_PATH.relative_to(WORKSPACE_ROOT)} is missing — copy esp32-node/ota.env.example and fill in "
                "your Wi-Fi details (nodes updated without them can only be updated over USB again)"]
    ssid = parse_env(text).get("OTA_WIFI_SSID", "").strip()
    if not ssid:
        return [f"OTA_WIFI_SSID is empty in {OTA_ENV_PATH.relative_to(WORKSPACE_ROOT)} — nodes updated to this build "
                "could only be updated over USB again"]
    return []


def publish_firmware_commands(tmp_dir: str, firmware_dir: str, board: str) -> list[str]:
    """Moves one board's uploaded files into place: the image first, then its
    version line, each via a temp name + rename, so a node never reads a
    half-written file or a version line for an image that isn't there yet."""
    cmds = [f"install -d -m 755 {firmware_dir}"]
    for name in (f"esp32-node-{board}.bin", f"esp32-node-{board}.version"):
        cmds += [f"install -m 644 {tmp_dir}/{name} {firmware_dir}/.{name}.new",
                 f"mv -f {firmware_dir}/.{name}.new {firmware_dir}/{name}"]
    return cmds


def build_firmware_image(sha: str, board: str) -> bytes:
    """Builds esp32-node (release) for `board` with `sha` as its GIT_SHA —
    the same one the published version line gets, so a node that installed
    it reports exactly that version — and returns its app image."""
    export = Path.home() / "export-esp.sh"
    prefix = f"source {shlex.quote(str(export))} && " if export.exists() else ""
    info(f"building esp32-node for {board} (release)")
    subprocess.run(["bash", "-c", prefix + f"cargo build --release --features board-{board}"], cwd=WORKSPACE_ROOT / "esp32-node", check=True,
                   env={**os.environ, "GIT_SHA": sha})
    with tempfile.TemporaryDirectory() as tmp:
        out = Path(tmp) / "esp32-node.bin"
        subprocess.run(["espflash", "save-image", "--chip", "esp32s3", str(WORKSPACE_ROOT / ESP32_NODE_ELF), str(out)],
                       check=True, capture_output=True, text=True)
        return out.read_bytes()


def deploy_firmware(remote: Remote, *, dry_run: bool, ota_env_text: str | None,
                    build: Callable[[str, str], bytes] = build_firmware_image) -> int:
    """Builds the node firmware for every board (one GIT_SHA for all) and
    publishes the images that changed, for OTA updates."""
    errors = check_ota_env(ota_env_text)
    if errors:
        raise DeployError("; ".join(errors))
    if dry_run:
        info(f"dry run: would build esp32-node for {', '.join(NODE_BOARDS)} and publish to "
             f"{remote.host}:{FIRMWARE_DIR}; nothing changed")
        return 0
    sha = git_sha()
    version = f"{read_version()}+{sha}"
    images: dict[str, bytes] = {}
    for board in NODE_BOARDS:
        try:
            images[board] = build(sha, board)
        except subprocess.CalledProcessError as e:
            raise DeployError(f"building esp32-node for {board} failed: {(e.stderr or '').strip() or e}") from e
        if len(images[board]) > FIRMWARE_SLOT_SIZE:
            raise DeployError(f"esp32-node {board} image is {len(images[board])} bytes, more than an OTA slot "
                              f"holds ({FIRMWARE_SLOT_SIZE}); nothing published")
    lines = {board: firmware_version_line(version, image, board) for board, image in images.items()}
    changed = [b for b in NODE_BOARDS
               if read_remote_file(remote, f"{FIRMWARE_DIR}/esp32-node-{b}.version") != lines[b]]
    if not changed:
        info(f"{remote.host} already publishes {version} for every board")
        return 0
    remote.authenticate_sudo()
    tmp = remote.run("mktemp -d").stdout.strip()
    commands: list[str] = []
    for board in changed:
        with tempfile.NamedTemporaryFile(delete=False) as f:
            f.write(images[board])
            local = f.name
        try:
            remote.copy(local, f"{tmp}/esp32-node-{board}.bin")
        finally:
            os.unlink(local)
        remote.write_file(lines[board], f"{tmp}/esp32-node-{board}.version")
        commands += publish_firmware_commands(tmp, FIRMWARE_DIR, board)
    remote.sudo(" && ".join(commands) + f" && rm -rf {tmp}")
    for board in changed:
        info(f"published esp32-node {version} for {board} ({len(images[board])} bytes) on {remote.host}")
    print("    update nodes from lora-tui (u) or the Radio page")
    return 0


def read_remote_file(remote: Remote, path: str) -> str | None:
    result = remote.run(f"if [ -f {path} ]; then cat {path}; else exit 3; fi", check=False)
    if result.returncode == 0:
        return result.stdout
    if result.returncode == 3:
        return None
    raise DeployError(f"could not read {path} on {remote.host}: {result.stderr.strip()}")


def show_env_plan(plan: EnvPlan) -> None:
    path = plan.spec.path
    if plan.created:
        info(f"{path} doesn't exist yet — it will be created from the template")
    elif plan.changed:
        info(f"{path} will change:")
        diff = difflib.unified_diff((plan.existing or "").splitlines(), plan.new_text.splitlines(),
                                    "current", "new", lineterm="", n=0)
        for line in diff:
            if not line.startswith(("---", "+++", "@@")):
                print(f"    {line}")
    else:
        info(f"{path} is up to date")
    for key in plan.added_keys:
        info(f"adding missing required key {key} with its default")
    for w in plan.warnings:
        warn(w)
    for e in plan.errors:
        print(f"error: {e}", file=sys.stderr)


def cross_build(rust_target: str, sha: str, names: list[str]) -> None:
    """Cross-compiles the services and copies their binaries into their image contexts."""
    if shutil.which("cross") is None:
        raise DeployError("`cross` not found — install it with: cargo install cross")
    engine = os.environ.get("CROSS_CONTAINER_ENGINE", "podman")
    if shutil.which(engine) is None:
        raise DeployError(f"container engine '{engine}' not found (needed by cross) — install it or set CROSS_CONTAINER_ENGINE=docker")
    info(f"cross-compiling {', '.join(names)} for {rust_target} (using {engine})")
    # GIT_SHA is computed here, on the host, because cross builds inside a
    # container that can't see a worktree's real .git — Cross.toml passes it
    # through, build.rs reads it.
    env = {**os.environ, "GIT_SHA": sha, "CROSS_CONTAINER_ENGINE": engine}
    packages = [a for n in names for a in ("-p", SERVICES[n].package)]
    result = subprocess.run(["cross", "build", "--release", *packages, "--target", rust_target],
                            cwd=WORKSPACE_ROOT, env=env, check=False)
    if result.returncode != 0:
        raise DeployError("cross build failed")
    target_dir = Path(os.environ.get("CARGO_TARGET_DIR", WORKSPACE_ROOT / "target"))
    for n in names:
        for b in SERVICES[n].binaries:
            built = target_dir / rust_target / "release" / b
            if not built.is_file():
                raise DeployError(f"expected binary not found at {built}")
            shutil.copy2(built, WORKSPACE_ROOT / SERVICES[n].context / b)


def fingerprint_files(root: Path, files: list[str]) -> str:
    """A hash of the given files' paths and contents, independent of list order."""
    h = hashlib.sha256()
    for rel in sorted(files):
        h.update(rel.encode() + b"\0")
        h.update((root / rel).read_bytes())
        h.update(b"\0")
    return h.hexdigest()[:16]


def service_files(name: str) -> list[str]:
    """The files a service's image is built from: tracked or new, not ignored
    (so the built binaries copied into the image context don't count)."""
    paths = [*SERVICES[name].inputs, *COMMON_INPUTS, SERVICES[name].context]
    out = subprocess.run(["git", "ls-files", "-co", "--exclude-standard", "--", *paths],
                         cwd=WORKSPACE_ROOT, capture_output=True, text=True, check=True).stdout
    return [f for f in out.splitlines() if (WORKSPACE_ROOT / f).is_file()]


def service_fingerprint(name: str) -> str:
    return fingerprint_files(WORKSPACE_ROOT, service_files(name))


@dataclass(frozen=True)
class RemoteImage:
    fingerprint: str | None     # label on the host's current image
    image_id: str | None        # that image's id
    container_image: str | None  # the image the container runs
    running: bool


def remote_image_script(name: str) -> str:
    return f"""\
fp=$(podman image inspect localhost/{name}:latest --format '{{{{index .Config.Labels "{FINGERPRINT_LABEL}"}}}}' 2>/dev/null)
id=$(podman image inspect localhost/{name}:latest --format '{{{{.Id}}}}' 2>/dev/null)
ci=$(podman container inspect {name} --format '{{{{.Image}}}}' 2>/dev/null)
run=$(podman container inspect {name} --format '{{{{.State.Running}}}}' 2>/dev/null)
echo "${{fp:--}} ${{id:--}} ${{ci:--}} ${{run:-false}}"
"""


def parse_remote_image(out: str) -> RemoteImage | None:
    """Parses REMOTE_IMAGE_SCRIPT's output; '-' or '<no value>' = unknown;
    None = no image on the host yet."""
    def val(v: str) -> str | None:
        return None if v in ("-", "<no value>", "") else v
    parts = out.split()
    if len(parts) != 4 or val(parts[1]) is None:
        return None
    fp, image_id, container_image, running = parts
    return RemoteImage(val(fp), val(image_id), val(container_image), running == "true")


def decide_action(local_fp: str, remote: RemoteImage | None, env_changed: bool) -> str:
    """'build' (new code), 'restart' (same image, but settings changed or the
    container isn't running it), or 'unchanged'."""
    if remote is None or remote.fingerprint != local_fp:
        return "build"
    if env_changed or not remote.running or remote.container_image != remote.image_id:
        return "restart"
    return "unchanged"



def ensure_podman_compose(remote: Remote) -> None:
    """podman-compose itself, catatonit (the init behind `init: true`), and
    podman-restart.service, which starts `restart: always` containers at boot."""
    remote.sudo(
        "if ! dpkg -s podman-compose catatonit >/dev/null 2>&1; then "
        "  echo 'Installing podman-compose and catatonit'; "
        "  apt-get install -y --no-install-recommends podman-compose catatonit "
        "  || { apt-get update && apt-get install -y --no-install-recommends podman-compose catatonit; }; "
        "fi && systemctl enable --quiet podman-restart.service",
        stream=True,
    )


def sync_sources(remote: Remote) -> None:
    user = remote.run("whoami").stdout.strip()
    remote.sudo(f"mkdir -p {REMOTE_DIR} && chown {shlex.quote(user)} {REMOTE_DIR}")
    info(f"syncing compose files and the image context to {remote.host}:{REMOTE_DIR}")
    # --relative keeps e.g. loc-server/container/ at the same path on
    # the host; --delete only acts inside the synced folders (so 0.4.x's
    # compose files go, and their container dirs are left alone).
    rsync = subprocess.run(
        ["rsync", "-az", "--relative", "--delete",
         "-e", shlex.join(["ssh", *remote.ssh_opts]),
         *[f"./{p}" for p in SYNC_PATHS], f"{remote.host}:{REMOTE_DIR}/"],
        cwd=WORKSPACE_ROOT, check=False,
    )
    if rsync.returncode != 0:
        raise DeployError("rsync failed")


def write_env(remote: Remote, plan: EnvPlan) -> None:
    if not plan.changed:
        return
    path = plan.spec.path
    stamp = time.strftime("%Y%m%d-%H%M%S")
    tmp = f"/tmp/{NAME}-env.new"
    remote.write_file(plan.new_text, tmp)
    remote.sudo(f"mkdir -p {shlex.quote(os.path.dirname(path))} && "
                f"if [ -f {path} ]; then cp -p {path} {path}.bak-{stamp}; fi && "
                f"install -m 644 {tmp} {path} && rm -f {tmp}")
    info(f"wrote {path}" + ("" if plan.created else f" (previous version saved as {path}.bak-{stamp})"))


def compose_command(compose_file: str, args: str, sha: str, fingerprint: str | None = None) -> str:
    # podman-compose 1.3 changes into the compose file's folder and then opens
    # the file by the name it was given — so run from that folder.
    # Builds use the host's network: a Docker daemon on the same host sets
    # the FORWARD policy to DROP, which silently blocks podman's build
    # bridge. The running container already uses host networking.
    build_net = "--podman-build-args=--network=host " if args.split()[0] == "build" else ""
    fp_env = f"LOC_FP={shlex.quote(fingerprint)} " if fingerprint else ""
    return (f"cd {REMOTE_DIR}/compose && env GIT_SHA={shlex.quote(sha)} {fp_env}"
            f"podman-compose {build_net}-f {compose_file} {args}")


def compose(remote: Remote, name: str, args: str, sha: str, fingerprint: str | None = None,
            compose_file: str | None = None) -> None:
    remote.sudo(compose_command(compose_file or SERVICES[name].compose_file, args, sha, fingerprint), stream=True)


# Removes the 0.4.x containers (their volumes, env files and databases stay).
REMOVE_OLD_CONTAINERS = (
    f"for c in {' '.join(OLD_CONTAINERS)}; do "
    'if podman container exists "$c"; then echo "Removing the old $c container"; podman rm -f "$c" >/dev/null; fi; '
    "done"
)


# Firmware published by 0.4.x (LORA_FIRMWARE_DIR's default): moved, not
# copied — it holds the Wi-Fi password — so nodes in the field can update
# right after the upgrade without `deploy.py esp32-node` first.
OLD_FIRMWARE_DIR = "/var/lib/lora-server/firmware"
MOVE_OLD_FIRMWARE = (
    f"if [ -d {OLD_FIRMWARE_DIR} ] && [ ! -e {FIRMWARE_DIR} ]; then "
    f"mkdir -p {os.path.dirname(FIRMWARE_DIR)} && mv {OLD_FIRMWARE_DIR} {FIRMWARE_DIR} && "
    f"echo 'Moved the published node firmware to {FIRMWARE_DIR}'; fi"
)

# How to get 0.4.x back after a failed upgrade (also in the protocol doc).
ROLLBACK_HINT = (
    f"To go back to 0.4.x: `ssh <host> sudo podman rm -f {NAME}`, then run the 0.4.x scripts/deploy.py "
    "(check out the commit deployed before) with `all <host>` — its env files, volumes and databases were "
    "left as they were. Punches received since the upgrade are only in /var/lib/loc-server/loc.db."
)


def verify(remote: Remote, since_epoch: str, sha: str | None, port: int, timeout_s: int = 60) -> None:
    """Waits for the radio (journal) and the web server (/health). `sha` =
    the version just built, checked against the startup line; None after a
    restart without a rebuild."""
    info("waiting for the server's web server")
    deadline = time.monotonic() + timeout_s
    lines: list[str] = []
    while time.monotonic() < deadline:
        time.sleep(2)
        journal = remote.run(f"journalctl CONTAINER_NAME={NAME} --since @{since_epoch} -o cat --no-pager", check=False)
        lines = [l for l in journal.stdout.splitlines() if l.strip()]
        if any(l.startswith("Error:") for l in lines):
            break
        web_up = remote.run(f"curl -fsS http://127.0.0.1:{port}/health", check=False).returncode == 0
        if web_up:
            start = next((l for l in lines if " starting " in l), "")
            for l in lines:
                if " starting " in l or "imported" in l or "0.4.x" in l:
                    print(f"    {l}")
            if sha and sha not in start:
                warn(f"the running version doesn't look like {sha} — check the line above")
            info(f"web server is up on port {port}")
            return
    print("\n".join(f"    {l}" for l in lines[-15:]) or "    (no log output)", file=sys.stderr)
    state = remote.sudo(f"podman inspect -f '{{{{.State.Status}}}}' {NAME}", check=False).stdout.strip()
    raise DeployError(f"{NAME} didn't bring up its web server within {timeout_s}s (container: "
                      f"{state or 'missing'}) — see the log above, or: ssh {remote.host} journalctl CONTAINER_NAME={NAME}. "
                      + ROLLBACK_HINT.replace("<host>", remote.host))


def verify_gateway(remote: Remote, since_epoch: str, timeout_s: int = 60) -> None:
    """Waits for the Pi gateway's radio, then its first successful sync."""
    info("waiting for the gateway's radio")
    deadline = time.monotonic() + timeout_s
    lines: list[str] = []
    while time.monotonic() < deadline:
        time.sleep(2)
        journal = remote.run(f"journalctl CONTAINER_NAME=loc-gateway --since @{since_epoch} -o cat --no-pager", check=False)
        lines = [l for l in journal.stdout.splitlines() if l.strip()]
        if any(l.startswith("Error:") for l in lines):
            break
        if any("radio module ready" in l for l in lines):
            for l in lines:
                if " starting" in l or "radio module ready" in l or "sync failed" in l:
                    print(f"    {l}")
            info("gateway radio is up (its syncs show on the Radio page)")
            return
    print("\n".join(f"    {l}" for l in lines[-15:]) or "    (no log output)", file=sys.stderr)
    raise DeployError(f"loc-gateway didn't bring up the radio within {timeout_s}s — see the log above, or: "
                      f"ssh {remote.host} journalctl CONTAINER_NAME=loc-gateway")


def deploy(remote: Remote, plans: dict[str, EnvPlan], rust_target: str, sha: str) -> None:
    if shutil.which("rsync") is None:
        raise DeployError("rsync not found locally")

    ensure_podman_compose(remote)
    names = list(plans)
    fingerprints = {n: service_fingerprint(n) for n in names}
    old_running = remote.sudo(
        f"for c in {' '.join(OLD_CONTAINERS)}; do podman container exists $c && echo $c; done", check=False
    ).stdout.split()
    actions = {}
    for n in names:
        image = parse_remote_image(remote.sudo(remote_image_script(n), check=False).stdout)
        actions[n] = decide_action(fingerprints[n], image, plans[n].changed or bool(old_running))
        info({"build": f"{n}: changed — building",
              "restart": f"{n}: code unchanged, restarting (settings changed or not running)",
              "unchanged": f"{n}: unchanged — left running"}[actions[n]])
    to_build = [n for n in names if actions[n] == "build"]
    to_start = [n for n in names if actions[n] != "unchanged"]
    if not to_start:
        info("nothing to do")
        return

    if to_build:
        cross_build(rust_target, sha, to_build)
    sync_sources(remote)
    if "loc-server" in to_build:
        # lora-tui on the host too: `ssh host lora-tui` keeps working (it
        # attaches to the server's web port over host networking).
        remote.sudo(f"install -m 755 {REMOTE_DIR}/{SERVICES['loc-server'].context}/lora-tui /usr/local/bin/lora-tui")
    remote.sudo("mkdir -p /var/lib/loc-server /var/lib/lora-server /var/lib/loc-gateway")
    for plan in plans.values():
        write_env(remote, plan)
    for n in to_build:
        info(f"building the {n} image")
        compose(remote, n, "build", sha, fingerprints[n])

    # Switch-over, kept short: only now stop whatever ran before. The 0.4.x
    # and 0.5.x containers hold the radio: removed before the gateway starts.
    out = remote.sudo(LEGACY_LORA_CLEANUP).stdout.strip()
    if out:
        print(out)
    out = remote.sudo(DOCKER_ROC_MIGRATION).stdout.strip()
    for line in out.splitlines():
        if line.startswith("MIGRATED "):
            info(f"copied roc-server's punch database from Docker volume {line.split()[1]} into podman volume "
                 "roc-server-data (the Docker volume is kept as a backup); it is imported on the first start")
        else:
            print(line)
    out = remote.sudo(REMOVE_OLD_CONTAINERS).stdout.strip()
    if out:
        print(out)
    out = remote.sudo(MOVE_OLD_FIRMWARE).stdout.strip()
    if out:
        info(out)

    since = remote.run("date +%s").stdout.strip()
    # The server first: the gateway syncs with it.
    for n in [x for x in ("loc-server", "loc-gateway") if x in to_start]:
        info(f"starting {n}")
        try:
            compose(remote, n, "up -d --no-build --force-recreate", sha)
        except DeployError as e:
            raise DeployError(f"{e}. {ROLLBACK_HINT.replace('<host>', remote.host)}") from e
    remote.sudo("podman image prune -f >/dev/null", check=False)
    if "loc-server" in to_start:
        verify(remote, since, sha if "loc-server" in to_build else None, listen_port(plans["loc-server"].values))
    if "loc-gateway" in to_start:
        verify_gateway(remote, since)


def verify_relay(remote: Remote, since_epoch: str, values: dict[str, str], timeout_s: int = 60) -> None:
    """Waits for the relay (journal). Bundled mode: then Caddy and
    https://domain/health, which fails until DNS points here and Caddy has its
    certificate, so that part only warns. Behind an existing proxy: the relay
    must answer on its private address (the proxy's side is the operator's)."""
    domain = values["LOC_RELAY_DOMAIN"]
    bundled = values.get("LOC_RELAY_PROXY", "bundled") == "bundled"
    info("waiting for the relay")
    deadline = time.monotonic() + timeout_s
    up = False
    while time.monotonic() < deadline:
        time.sleep(2)
        # sudo: the ssh user usually isn't in the journal group on a VPS.
        journal = remote.sudo(f"journalctl CONTAINER_NAME=loc-relay --since @{since_epoch} -o cat --no-pager", check=False)
        lines = [l for l in journal.stdout.splitlines() if l.strip()]
        if any(l.startswith("Error:") for l in lines):
            raise DeployError("loc-relay failed to start:\n  " + "\n  ".join(lines[-8:]))
        if any("loc-relay listening on" in l for l in lines):
            up = True
            break
    if not up:
        hint = ("" if bundled else f" (is {values['LOC_RELAY_LISTEN'].rpartition(':')[0]} an address of this host? the "
                                   "proxy's Docker network must exist)")
        raise DeployError(f"loc-relay didn't report listening within {timeout_s}s{hint} — check "
                          "`journalctl CONTAINER_NAME=loc-relay`")
    if not bundled:
        listen = values["LOC_RELAY_LISTEN"]
        if remote.run(f"curl -fsS --max-time 5 http://{listen}/health", check=False).returncode != 0:
            raise DeployError(f"the relay is up but doesn't answer on http://{listen}/health")
        info(f"the relay answers on http://{listen}/health (private address; your proxy is not changed)")
        return
    caddy = remote.sudo("podman ps --format '{{.Names}}'", check=False).stdout.split()
    if "loc-relay-caddy" not in caddy:
        raise DeployError("Caddy (loc-relay-caddy) isn't running — check `journalctl CONTAINER_NAME=loc-relay-caddy`")
    info(f"checking https://{domain}/health (a certificate can take a minute)")
    for _ in range(6):
        if remote.run(f"curl -fsS --max-time 10 https://{domain}/health", check=False).returncode == 0:
            info(f"https://{domain}/health answers")
            return
        time.sleep(5)
    warn(f"https://{domain}/health doesn't answer yet: check that {domain} points at this host and that ports 80 and "
         "443 are open (journalctl CONTAINER_NAME=loc-relay-caddy shows the certificate request)")


def deploy_relay(remote: Remote, plan: EnvPlan, rust_target: str, sha: str) -> None:
    if shutil.which("rsync") is None:
        raise DeployError("rsync not found locally")
    ensure_podman_compose(remote)
    fingerprint = service_fingerprint("loc-relay")
    image = parse_remote_image(remote.sudo(remote_image_script("loc-relay"), check=False).stdout)
    bundled = plan.values.get("LOC_RELAY_PROXY", "bundled") == "bundled"
    compose_file = relay_compose_file(plan.values)
    caddyfile = (WORKSPACE_ROOT / "loc-relay" / "Caddyfile").read_text()
    remote_caddyfile = read_remote_file(remote, "/etc/loc-relay/Caddyfile") if bundled else caddyfile
    action = decide_action(fingerprint, image, plan.changed or remote_caddyfile != caddyfile)
    info({"build": "loc-relay: changed — building",
          "restart": "loc-relay: code unchanged, restarting (settings changed or not running)",
          "unchanged": "loc-relay: unchanged — left running"}[action])
    if action == "unchanged":
        return
    if action == "build":
        cross_build(rust_target, sha, ["loc-relay"])
    sync_sources(remote)
    remote.sudo("mkdir -p /var/lib/loc-relay /etc/loc-relay")
    write_env(remote, plan)
    if bundled:
        tmp = "/tmp/loc-relay-Caddyfile.new"
        remote.write_file(caddyfile, tmp)
        remote.sudo(f"install -m 644 {tmp} /etc/loc-relay/Caddyfile && rm -f {tmp}")
    if action == "build":
        info("building the loc-relay image")
        compose(remote, "loc-relay", "build", sha, fingerprint, compose_file)
    since = remote.run("date +%s").stdout.strip()
    info("starting loc-relay" + (" and Caddy" if bundled else " (behind your existing proxy)"))
    compose(remote, "loc-relay", "up -d --no-build --force-recreate", sha, None, compose_file)
    remote.sudo("podman image prune -f >/dev/null", check=False)
    verify_relay(remote, since, plan.values)


def deploy_relay_main(remote: Remote, relay_sets: dict[str, str], dry_run: bool) -> int:
    info(f"connecting to {remote.host}")
    arch = remote.run("uname -m").stdout.strip()
    rust_target = RUST_TARGETS.get(arch, "")
    if not rust_target:
        raise DeployError(f"unsupported remote architecture: {arch}")
    sha = git_sha()
    plan = plan_env(RELAY_ENV, read_remote_file(remote, RELAY_ENV.path), relay_sets, {})
    show_env_plan(plan)
    if plan.errors:
        raise DeployError(f"fix the settings above before deploying (nothing on {remote.host} was changed)")
    if dry_run:
        info(f"dry run: would deploy loc-relay version {sha} to {remote.host} ({arch}); nothing changed")
        return 0
    remote.authenticate_sudo()
    deploy_relay(remote, plan, rust_target, sha)
    domain = plan.values["LOC_RELAY_DOMAIN"]
    info(f"deploy complete: loc-relay {sha} on {remote.host}")
    if plan.values.get("LOC_RELAY_PROXY", "bundled") == "existing":
        listen = plan.values["LOC_RELAY_LISTEN"]
        host_ip, _, port = listen.rpartition(":")
        print("    NOT done (nothing of your existing proxy or firewall was touched). To publish the relay:")
        print("    1. add this site to your proxy's Caddyfile (back it up, `caddy validate`, then a graceful reload;")
        print("       a Caddyfile mounted as a single file must be overwritten in place, not replaced):")
        for line in relay_caddy_block(domain, listen).splitlines():
            print(f"         {line}")
        print("    2. let that proxy's Docker network reach the relay (if ufw is on):")
        print(f"         sudo ufw allow from {host_ip.rsplit('.', 1)[0]}.0/16 to {host_ip} port {port} proto tcp")
        print(f"    3. check from the proxy's container: docker exec <caddy-container> wget -qO- http://{listen}/health")
        print(f"    4. DNS: {domain} must point at this host (A record).")
        print("    docs/relay.md has the step-by-step.")
    print(f"    remote gateways: internet server address https://{domain}, key = the competition ID")
    print(f"    local server:    LOC_RELAY_URL=https://{domain}")
    print(f"    clear punches:   https://{domain}/clear")
    print(f"    logs: ssh {remote.host} journalctl -f CONTAINER_NAME=<loc-relay|loc-relay-caddy>")
    return 0


def main(argv: list[str] | None = None) -> int:
    # Keep stdout and stderr lines in order when piped (e.g. into a log).
    sys.stdout.reconfigure(line_buffering=True)
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("what", choices=[*TARGETS, "esp32-node"],
                        help="`loc-server` = the server, `loc-gateway` = the Pi as a LoRa gateway, `all` = both; "
                             "`loc-relay` = the relay on the VPS (with Caddy); "
                             "`esp32-node` = publish node firmware for OTA updates")
    parser.add_argument("host", help="ssh destination, e.g. lora-base-station or pi@raspberrypi.local")
    parser.add_argument("--set", action="append", default=[], metavar="KEY=VALUE",
                        help="change a setting in /etc/loc-server/env (LOC_*), /etc/loc-gateway/env "
                             "(LOC_GW_*) or /etc/loc-relay/env (LOC_RELAY_*), repeatable, e.g. --set LOC_GW_POWER=10")
    parser.add_argument("--dry-run", action="store_true",
                        help="only read and validate the host's config and show what would change")
    args = parser.parse_args(argv)

    remote = Remote(args.host)
    try:
        if args.what == "esp32-node":
            if args.set:
                raise DeployError("--set doesn't apply to esp32-node")
            ota_env = OTA_ENV_PATH.read_text() if OTA_ENV_PATH.exists() else None
            return deploy_firmware(remote, dry_run=args.dry_run, ota_env_text=ota_env)
        relay_sets, rest_sets = split_relay_sets(args.set)
        check_relay_sets(args.what, relay_sets, rest_sets)
        if args.what == "loc-relay":
            return deploy_relay_main(remote, relay_sets, args.dry_run)
        server_sets, gw_sets = parse_sets(rest_sets)
        names = targets(args.what)
        if gw_sets and "loc-gateway" not in names:
            raise DeployError("--set LOC_GW_*: that's the gateway's setting, which this deploy doesn't include")
        if server_sets and "loc-server" not in names:
            raise DeployError("--set LOC_*: that's the server's setting, which this deploy doesn't include")
        info(f"connecting to {args.host}")
        arch = remote.run("uname -m").stdout.strip()
        sha = git_sha()
        rust_target = RUST_TARGETS.get(arch, "")
        if not rust_target:
            raise DeployError(f"unsupported remote architecture: {arch}")

        existing = {n: read_remote_file(remote, spec.path) for n, spec in ENV_SPECS.items()}
        old: dict[str, str | None] = {}
        if existing["loc-server"] is None:
            old = {name: read_remote_file(remote, path) for name, path in OLD_ENV_PATHS.items()}
            if old["lora-server"] is None:
                old["lora-server"] = read_remote_file(remote, LEGACY_LORA_ENV)
            if any(v is not None for v in old.values()):
                split = split_host_error(old["lora-server"], old["roc-server"], old["dashboard"])
                if split:
                    raise DeployError(f"{split} (nothing on {args.host} was changed)")
                info("no /etc/loc-server/env yet — building it (and the gateway's) from the 0.4.x settings; "
                     "the old files are kept")
        plans = plan_envs(names, existing, old, server_sets, gw_sets)
        errors = False
        for plan in plans.values():
            show_env_plan(plan)
            errors |= bool(plan.errors)
        if errors:
            raise DeployError(f"fix the settings above before deploying (nothing on {args.host} was changed)")

        if args.dry_run:
            info(f"dry run: would deploy {', '.join(names)} version {sha} to {args.host} ({arch}); nothing changed")
            return 0

        remote.authenticate_sudo()
        deploy(remote, plans, rust_target, sha)
        info(f"deploy complete: {', '.join(names)} {sha} on {args.host}")
        if "loc-server" in plans:
            port = listen_port(plans["loc-server"].values)
            print(f"    pages: http://{args.host}:{port}/ (Radio), /meos, /monitor")
            print(f"    watch live traffic: ssh -t {args.host} lora-tui")
        print(f"    logs: ssh {args.host} journalctl -f CONTAINER_NAME=<{'|'.join(names)}>")
        return 0
    except DeployError as e:
        print(f"error: {e}", file=sys.stderr)
        return 1
    except KeyboardInterrupt:
        print("\ninterrupted", file=sys.stderr)
        return 130
    finally:
        remote.close()


if __name__ == "__main__":
    sys.exit(main())
