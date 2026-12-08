#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
"""Deploy lora-server and/or roc-server to a host as podman-compose containers.

    scripts/deploy.py all lora-base-station
    scripts/deploy.py lora-server lora-base-station --set LORA_POWER=10
    scripts/deploy.py roc-server some-other-host --set ROC_SERVER_COMPETITION_ID=spring-cup  (first install only)
    scripts/deploy.py all lora-base-station --dry-run
    scripts/deploy.py esp32-node lora-base-station   (publish node firmware for OTA updates)

Each target uses its own compose file in compose/ (lora-server.yml,
roc-server.yml, or all.yml for both on one machine). The repo's compose/
folder and the sources roc-server builds from are synced to
/opt/lora-online-control on the host, and the containers run rootful under
podman-compose with `restart: always` (podman-restart.service brings them
back at boot).

Asks for the remote sudo password once, up front (or not at all if
passwordless sudo works), and reuses it for every privileged step over one
shared ssh connection. Before building anything it reads each service's env
file from the host (/etc/lora-server/env, /etc/roc-server/env), adds
required keys that are missing, applies --set overrides and validates the
result; nothing on the host changes if validation fails. After starting the
containers it waits for each service to come up and fails loudly if one
doesn't.

lora-server's binaries are cross-compiled here (via `cross`, podman by
default — set CROSS_CONTAINER_ENGINE=docker to override) and packed into a
small image on the host; roc-server's image is built on the host from source.

`esp32-node` builds the node firmware here for every board (needs the esp
toolchain: ~/export-esp.sh) and publishes one app image per board to the host's
/var/lib/lora-server/firmware, where lora-server serves it to nodes that are
told to update over Wi-Fi (docs/devices/esp32-s3/ota-updates.md). Refuses
without Wi-Fi details in esp32-node/ota.env.

One-time migration, done automatically when found: the old lora-server
systemd service is removed, and an old Docker roc-server is stopped with its
punch database copied into the podman volume (the Docker volume is kept).
"""

from __future__ import annotations

import argparse
import difflib
import getpass
import hashlib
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
COMPOSE_FILES = {"lora-server": "lora-server.yml", "roc-server": "roc-server.yml", "dashboard": "dashboard.yml",
                 "all": "all.yml"}
# Everything is compiled on the deploying machine (cross); the host only gets
# the compose files and each service's runtime image context with its binary.
SYNC_PATHS = ["compose", "lora-online-control/container", "roc-server/container", "dashboard/container"]
LORA_IMAGE_CONTEXT = "lora-online-control/container"


@dataclass(frozen=True)
class Service:
    package: str            # cargo package to cross-compile
    binaries: tuple[str, ...]
    context: str            # runtime image context (gets the binaries)
    inputs: tuple[str, ...]  # repo paths whose contents decide whether a rebuild is needed


SERVICES = {
    "lora-server": Service("lora-server", ("lora-online-control", "lora-tui"), "lora-online-control/container",
                           ("lora-online-control", "sx127x", "sx126x", "monitor-rules")),
    "roc-server": Service("roc-server", ("roc-server",), "roc-server/container", ("roc-server",)),
    "dashboard": Service("dashboard", ("dashboard",), "dashboard/container", ("dashboard", "monitor-rules")),
}
# Inputs every service shares (workspace manifest, lockfile, version, cross config).
COMMON_INPUTS = ("Cargo.toml", "Cargo.lock", "VERSION", "Cross.toml")
FINGERPRINT_LABEL = "lora-online-control.fingerprint"

# esp32-node OTA firmware (docs/superpowers/specs/2026-12-05-ota-updates-design.md).
OTA_ENV_PATH = WORKSPACE_ROOT / "esp32-node" / "ota.env"
FIRMWARE_DIR = "/var/lib/lora-server/firmware"      # lora-server's LORA_FIRMWARE_DIR default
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

LORA_ENV_TEMPLATE = """\
# lora-server configuration, read by its container (compose/lora-server.yml).
# Change values with: scripts/deploy.py lora-server <host> --set KEY=VALUE
# (validates them first), or edit here and run, from /opt/lora-online-control/compose:
#   sudo podman-compose -f lora-server.yml up -d --force-recreate
LORA_RESET_PIN=25
# SF12 trades bitrate for range (see docs/protocols/lora_online_control_protocol.md,
# "RF Parameters") — must match every field node's own setting exactly, since
# this is commissioning-time only, not remotely changeable: a mismatch means
# the node and base station simply never hear each other.
LORA_SF=12
LORA_BW_HZ=125000
LORA_CR=5
# The only guard against cross-talk with another event running this same
# firmware nearby. 18 (0x12) is a very common LoRa default — change it for a
# real deployment, and make every node's sync word match exactly.
LORA_SYNC_WORD=18
# In MHz, not Hz. 433.92 keeps a 125kHz signal inside the EU 433.05-434.79MHz band.
LORA_FREQ=433.92
LORA_ADDR=0
LORA_DEST=1
# dBm. 10 is the EU limit (10mW ERP) in the 433MHz band.
LORA_POWER=10
LORA_HEARTBEAT_INTERVAL=60
LORA_HEALTH_LISTEN=0.0.0.0:8081
LORA_HEALTH_CHECK_INTERVAL_SECS=30
# roc-server's own /health, for the mutual reachability check, and where
# punches are pushed. 127.0.0.1 when roc-server runs on this same host.
LORA_ROC_HEALTH_URL=http://127.0.0.1:8080/health
LORA_PUSH_TO=http://127.0.0.1:8080/punches
# Mandatory — the daemon refuses to start without it. Must equal roc-server's
# and MEOS's Online Input setting. Only the starting value: once the ID is
# changed on the status page or the competition monitor, the saved value
# wins and this is ignored.
LORA_COMPETITION_ID=your-competition-id
# Optional: the competition monitor's address, linked from the status page.
#LORA_DASHBOARD_URL=http://lora-base-station:8090
"""

ROC_ENV_TEMPLATE = """\
# roc-server configuration, read by its container (compose/roc-server.yml).
# Change values with: scripts/deploy.py roc-server <host> --set KEY=VALUE
ROC_SERVER_LISTEN=0.0.0.0:8080
# lora-server's /health, for the mutual reachability check. 127.0.0.1 when
# lora-server runs on this same host; comment out to disable the check.
ROC_SERVER_LORA_HEALTH_URL=http://127.0.0.1:8081/health
# Mandatory. Must equal lora-server's and MEOS's Online Input setting; only
# punches tagged with it are served. Only the starting value: once the ID is
# changed on the status page or the competition monitor (do that for every
# event), the saved value wins and this is ignored.
ROC_SERVER_COMPETITION_ID=your-competition-id
# Optional: the competition monitor's address, linked from the status page.
#ROC_SERVER_DASHBOARD_URL=http://lora-base-station:8090
"""

DASHBOARD_ENV_TEMPLATE = """\
# Competition monitor configuration, read by its container (compose/dashboard.yml).
# Change values with: scripts/deploy.py dashboard <host> --set KEY=VALUE
DASHBOARD_LISTEN=0.0.0.0:8090
# Where the dashboard reaches the two services. 127.0.0.1 when they run on
# this same host.
DASHBOARD_LORA_URL=http://127.0.0.1:8082
DASHBOARD_ROC_URL=http://127.0.0.1:8080
# Warning thresholds in seconds (defaults shown), e.g.:
#DASHBOARD_NODE_WARN_SECS=150
#DASHBOARD_NODE_ALARM_SECS=300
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


def validate_lora_env(values: dict[str, str]) -> tuple[list[str], list[str]]:
    """Returns (errors, warnings). Errors block the deploy; warnings don't."""
    errors: list[str] = []
    warnings: list[str] = []

    def integer(key: str, lo: int, hi: int) -> int | None:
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

    integer("LORA_RESET_PIN", 0, 27)
    integer("LORA_SF", 7, 12)
    integer("LORA_CR", 5, 8)
    integer("LORA_SYNC_WORD", 0, 255)
    integer("LORA_ADDR", 0, 65535)
    integer("LORA_DEST", 0, 65535)
    integer("LORA_HEARTBEAT_INTERVAL", 0, 86_400)
    power = integer("LORA_POWER", 2, 20)

    bw_hz = integer("LORA_BW_HZ", 1, 1_000_000)
    if bw_hz is not None and bw_hz not in SUPPORTED_BW_HZ:
        errors.append(f"LORA_BW_HZ={bw_hz} is not a supported bandwidth ({', '.join(map(str, sorted(SUPPORTED_BW_HZ)))})")
        bw_hz = None

    freq = None
    raw_freq = values.get("LORA_FREQ")
    if raw_freq is None:
        errors.append("LORA_FREQ is missing")
    else:
        try:
            freq = float(raw_freq)
        except ValueError:
            errors.append(f"LORA_FREQ={raw_freq} is not a number")
        else:
            if freq >= 100_000:
                errors.append(f"LORA_FREQ={raw_freq} looks like Hz — it's in MHz, e.g. LORA_FREQ={freq / 1e6:g}")
                freq = None
            elif not (410 <= freq <= 493 or 850 <= freq <= 930):
                errors.append(f"LORA_FREQ={raw_freq} MHz is outside the radio's bands (410-493 or 850-930)")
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
            warnings.append(f"LORA_POWER={power}dBm is over the EU {EU_433_MAX_DBM}dBm limit in the 433MHz band")

    _check_competition_id(values, "LORA_COMPETITION_ID", errors)
    return errors, warnings


def validate_roc_env(values: dict[str, str]) -> tuple[list[str], list[str]]:
    errors: list[str] = []
    listen = values.get("ROC_SERVER_LISTEN")
    if listen is not None:
        m = LISTEN_RE.match(listen)
        if not m or not 1 <= int(m[1]) <= 65535:
            errors.append(f"ROC_SERVER_LISTEN={listen} should be address:port, e.g. 0.0.0.0:8080")
    url = values.get("ROC_SERVER_LORA_HEALTH_URL")
    if url is not None and not url.startswith(("http://", "https://")):
        errors.append(f"ROC_SERVER_LORA_HEALTH_URL={url} should be an http:// URL")
    _check_competition_id(values, "ROC_SERVER_COMPETITION_ID", errors)
    return errors, []


def validate_dashboard_env(values: dict[str, str]) -> tuple[list[str], list[str]]:
    errors: list[str] = []
    listen = values.get("DASHBOARD_LISTEN")
    if listen is not None:
        m = LISTEN_RE.match(listen)
        if not m or not 1 <= int(m[1]) <= 65535:
            errors.append(f"DASHBOARD_LISTEN={listen} should be address:port, e.g. 0.0.0.0:8090")
    for key in ("DASHBOARD_LORA_URL", "DASHBOARD_ROC_URL"):
        url = values.get(key)
        if not url:
            errors.append(f"{key} is missing — where the dashboard reaches that service, e.g. http://127.0.0.1:8082")
        elif not url.startswith(("http://", "https://")):
            errors.append(f"{key}={url} should be an http:// URL")
    return errors, []


@dataclass(frozen=True)
class EnvSpec:
    service: str
    path: str
    prefix: str
    template: str
    # Keys that get the template's default when missing. lora-server needs
    # its radio settings spelled out; roc-server's flags all have defaults.
    required: tuple[str, ...]
    validate: Callable[[dict[str, str]], tuple[list[str], list[str]]]


LORA_ENV = EnvSpec(
    "lora-server", "/etc/lora-server/env", "LORA_", LORA_ENV_TEMPLATE,
    ("LORA_RESET_PIN", "LORA_SF", "LORA_BW_HZ", "LORA_CR", "LORA_SYNC_WORD",
     "LORA_FREQ", "LORA_ADDR", "LORA_DEST", "LORA_POWER", "LORA_HEARTBEAT_INTERVAL"),
    validate_lora_env,
)
ROC_ENV = EnvSpec("roc-server", "/etc/roc-server/env", "ROC_SERVER_", ROC_ENV_TEMPLATE, (), validate_roc_env)
DASHBOARD_ENV = EnvSpec(
    "dashboard", "/etc/dashboard/env", "DASHBOARD_", DASHBOARD_ENV_TEMPLATE,
    ("DASHBOARD_LORA_URL", "DASHBOARD_ROC_URL"), validate_dashboard_env,
)
ENV_SPECS = {s.service: s for s in (LORA_ENV, ROC_ENV, DASHBOARD_ENV)}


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


def parse_sets(sets: list[str], services: list[str]) -> dict[str, dict[str, str]]:
    """Splits --set KEY=VALUE by service, using the key's prefix."""
    result: dict[str, dict[str, str]] = {s: {} for s in services}
    for item in sets:
        key, sep, value = item.partition("=")
        if not sep or not ENV_LINE.match(f"{key}={value}"):
            raise DeployError(f"--set {item!r}: expected KEY=VALUE")
        spec = next((s for s in ENV_SPECS.values() if key.startswith(s.prefix)), None)
        if spec is None:
            prefixes = " or ".join(f"{s.prefix}*" for s in ENV_SPECS.values())
            raise DeployError(f"--set {key}: only {prefixes} settings can be set")
        if spec.service not in services:
            raise DeployError(f"--set {key}: that's a {spec.service} setting, which this deploy doesn't include")
        result[spec.service][key] = value
    return result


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


def competition_id_mismatch(lora: dict[str, str] | None, roc: dict[str, str] | None) -> str | None:
    """lora-server's pushes are rejected by a roc-server with a different
    competition ID — worth refusing when both live on one host."""
    if lora is None or roc is None:
        return None
    a, b = lora.get("LORA_COMPETITION_ID"), roc.get("ROC_SERVER_COMPETITION_ID")
    if a and b and a != b:
        return (f"LORA_COMPETITION_ID={a} and ROC_SERVER_COMPETITION_ID={b} differ, so roc-server would reject "
                f"every punch lora-server pushes — make them equal with --set")
    return None


def listen_port(values: dict[str, str], default: int = 8080, key: str = "ROC_SERVER_LISTEN") -> int:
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
    print("    update nodes from lora-tui (u) or the lora-server page")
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


def cross_build(rust_target: str, sha: str, services: list[str]) -> None:
    """Cross-compiles `services` and copies their binaries into their image contexts."""
    if shutil.which("cross") is None:
        raise DeployError("`cross` not found — install it with: cargo install cross")
    engine = os.environ.get("CROSS_CONTAINER_ENGINE", "podman")
    if shutil.which(engine) is None:
        raise DeployError(f"container engine '{engine}' not found (needed by cross) — install it or set CROSS_CONTAINER_ENGINE=docker")
    info(f"cross-compiling {', '.join(services)} for {rust_target} (using {engine})")
    # GIT_SHA is computed here, on the host, because cross builds inside a
    # container that can't see a worktree's real .git — Cross.toml passes it
    # through, each build.rs reads it.
    env = {**os.environ, "GIT_SHA": sha, "CROSS_CONTAINER_ENGINE": engine}
    packages = [arg for s in services for arg in ("-p", SERVICES[s].package)]
    result = subprocess.run(["cross", "build", "--release", *packages, "--target", rust_target],
                            cwd=WORKSPACE_ROOT, env=env, check=False)
    if result.returncode != 0:
        raise DeployError("cross build failed")
    target_dir = Path(os.environ.get("CARGO_TARGET_DIR", WORKSPACE_ROOT / "target"))
    for name in services:
        svc = SERVICES[name]
        for b in svc.binaries:
            built = target_dir / rust_target / "release" / b
            if not built.is_file():
                raise DeployError(f"expected binary not found at {built}")
            shutil.copy2(built, WORKSPACE_ROOT / svc.context / b)


def fingerprint_files(root: Path, files: list[str]) -> str:
    """A hash of the given files' paths and contents, independent of list order."""
    h = hashlib.sha256()
    for rel in sorted(files):
        h.update(rel.encode() + b"\0")
        h.update((root / rel).read_bytes())
        h.update(b"\0")
    return h.hexdigest()[:16]


def service_files(service: str) -> list[str]:
    """The files a service's image is built from: tracked or new, not ignored
    (so the built binaries copied into the image context don't count)."""
    paths = [*SERVICES[service].inputs, *COMMON_INPUTS]
    out = subprocess.run(["git", "ls-files", "-co", "--exclude-standard", "--", *paths],
                         cwd=WORKSPACE_ROOT, capture_output=True, text=True, check=True).stdout
    return [f for f in out.splitlines() if (WORKSPACE_ROOT / f).is_file()]


def service_fingerprint(service: str) -> str:
    return fingerprint_files(WORKSPACE_ROOT, service_files(service))


@dataclass(frozen=True)
class RemoteImage:
    fingerprint: str | None     # label on the host's current image
    image_id: str | None        # that image's id
    container_image: str | None  # the image the service's container runs
    running: bool


REMOTE_IMAGES_SCRIPT = f"""\
for s in {' '.join(SERVICES)}; do
  fp=$(podman image inspect localhost/$s:latest --format '{{{{index .Config.Labels "{FINGERPRINT_LABEL}"}}}}' 2>/dev/null)
  id=$(podman image inspect localhost/$s:latest --format '{{{{.Id}}}}' 2>/dev/null)
  ci=$(podman container inspect $s --format '{{{{.Image}}}}' 2>/dev/null)
  run=$(podman container inspect $s --format '{{{{.State.Running}}}}' 2>/dev/null)
  echo "$s ${{fp:--}} ${{id:--}} ${{ci:--}} ${{run:-false}}"
done
"""


def parse_remote_images(out: str) -> dict[str, RemoteImage]:
    """Parses REMOTE_IMAGES_SCRIPT's output; '-' or '<no value>' = unknown."""
    def val(v: str) -> str | None:
        return None if v in ("-", "<no value>", "") else v
    images: dict[str, RemoteImage] = {}
    for line in out.splitlines():
        parts = line.split()
        if len(parts) != 5 or parts[0] not in SERVICES:
            continue
        name, fp, image_id, container_image, running = parts
        if val(image_id) is None:
            continue
        images[name] = RemoteImage(val(fp), val(image_id), val(container_image), running == "true")
    return images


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
    info(f"syncing compose files and image contexts to {remote.host}:{REMOTE_DIR}")
    # --relative keeps e.g. roc-server/container/ at the same path on the
    # host; --delete only acts inside the synced folders.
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
    tmp = f"/tmp/{plan.spec.service}-env.new"
    remote.write_file(plan.new_text, tmp)
    remote.sudo(f"mkdir -p {shlex.quote(os.path.dirname(path))} && "
                f"if [ -f {path} ]; then cp -p {path} {path}.bak-{stamp}; fi && "
                f"install -m 644 {tmp} {path} && rm -f {tmp}")
    info(f"wrote {path}" + ("" if plan.created else f" (previous version saved as {path}.bak-{stamp})"))


def compose_command(compose_file: str, args: str, sha: str, services: list[str] | None = None,
                    fingerprints: dict[str, str] | None = None) -> str:
    # podman-compose 1.3 changes into the compose file's folder and then opens
    # the file by the name it was given — so run from that folder.
    # Builds use the host's network: a Docker daemon on the same host sets
    # the FORWARD policy to DROP, which silently blocks podman's build
    # bridge. The running containers already use host networking.
    build_net = "--podman-build-args=--network=host " if args.split()[0] == "build" else ""
    fp_env = "".join(f"LOC_FP_{name.upper().replace('-', '_')}={shlex.quote(fp)} "
                     for name, fp in (fingerprints or {}).items())
    targets = "".join(f" {shlex.quote(s)}" for s in (services or []))
    return (f"cd {REMOTE_DIR}/compose && env GIT_SHA={shlex.quote(sha)} {fp_env}"
            f"podman-compose {build_net}-f {compose_file} {args}{targets}")


def compose(remote: Remote, compose_file: str, args: str, sha: str, services: list[str] | None = None,
            fingerprints: dict[str, str] | None = None) -> None:
    remote.sudo(compose_command(compose_file, args, sha, services, fingerprints), stream=True)


def verify_lora_server(remote: Remote, since_epoch: str, sha: str | None, timeout_s: int = 40) -> None:
    """`sha` = the version just built, checked against the startup line;
    None after a restart without a rebuild (the version is unchanged)."""
    info("waiting for lora-server to bring up the radio")
    deadline = time.monotonic() + timeout_s
    lines: list[str] = []
    while time.monotonic() < deadline:
        time.sleep(2)
        journal = remote.run(f"journalctl CONTAINER_NAME=lora-server --since @{since_epoch} -o cat --no-pager", check=False)
        lines = [l for l in journal.stdout.splitlines() if l.strip()]
        if any(l.startswith("Error:") for l in lines):
            break
        if any("module ready" in l for l in lines):
            start = next((l for l in lines if "starting on" in l), "")
            for l in lines:
                if "starting on" in l or "module ready" in l:
                    print(f"    {l}")
            if sha and sha not in start:
                warn(f"the running version doesn't look like {sha} — check the line above")
            return
    print("\n".join(f"    {l}" for l in lines[-15:]) or "    (no log output)", file=sys.stderr)
    state = remote.sudo("podman inspect -f '{{.State.Status}}' lora-server", check=False).stdout.strip()
    raise DeployError(f"lora-server didn't bring up the radio within {timeout_s}s (container: {state or 'missing'}) — "
                      f"see the log above, or: ssh {remote.host} journalctl CONTAINER_NAME=lora-server")


def verify_roc_server(remote: Remote, port: int, timeout_s: int = 60) -> None:
    info("waiting for roc-server's /health")
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        if remote.run(f"curl -fsS http://127.0.0.1:{port}/health", check=False).returncode == 0:
            info(f"roc-server is up on port {port}")
            return
        time.sleep(2)
    raise DeployError(f"roc-server didn't answer on :{port}/health within {timeout_s}s — "
                      f"check: ssh {remote.host} journalctl CONTAINER_NAME=roc-server")


def verify_dashboard(remote: Remote, port: int, timeout_s: int = 60) -> None:
    info("waiting for the dashboard's /api/status")
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        if remote.run(f"curl -fsS -o /dev/null http://127.0.0.1:{port}/api/status", check=False).returncode == 0:
            info(f"dashboard is up on port {port}")
            return
        time.sleep(2)
    raise DeployError(f"the dashboard didn't answer on :{port}/api/status within {timeout_s}s — "
                      f"check: ssh {remote.host} journalctl CONTAINER_NAME=dashboard")


def deploy(remote: Remote, what: str, plans: dict[str, EnvPlan], rust_target: str, sha: str) -> None:
    compose_file = COMPOSE_FILES[what]
    if shutil.which("rsync") is None:
        raise DeployError("rsync not found locally")

    ensure_podman_compose(remote)
    fingerprints = {name: service_fingerprint(name) for name in plans}
    remote_images = parse_remote_images(remote.sudo(REMOTE_IMAGES_SCRIPT, check=False).stdout)
    actions = {name: decide_action(fingerprints[name], remote_images.get(name), plans[name].changed) for name in plans}
    for name, action in actions.items():
        info({"build": f"{name}: changed — building",
              "restart": f"{name}: code unchanged, restarting (settings changed or not running)",
              "unchanged": f"{name}: unchanged — left running"}[action])
    to_build = [n for n, a in actions.items() if a == "build"]
    to_start = [n for n, a in actions.items() if a != "unchanged"]
    if not to_start:
        info("nothing to do")
        return

    if to_build:
        cross_build(rust_target, sha, to_build)
    sync_sources(remote)
    if "lora-server" in to_build:
        # lora-tui on the host too: `ssh host lora-tui` keeps working (it
        # attaches to the container's dashboard port over host networking).
        remote.sudo(f"install -m 755 {REMOTE_DIR}/{LORA_IMAGE_CONTEXT}/lora-tui /usr/local/bin/lora-tui && "
                    "mkdir -p /var/lib/lora-server")
    for plan in plans.values():
        write_env(remote, plan)

    if to_build:
        info(f"building images: {', '.join(to_build)}")
        compose(remote, compose_file, "build", sha, to_build, {n: fingerprints[n] for n in to_build})

    # Switch-over, kept short: only now stop whatever ran before.
    if "lora-server" in to_start:
        out = remote.sudo(LEGACY_LORA_CLEANUP).stdout.strip()
        if out:
            print(out)
    if "roc-server" in to_start:
        out = remote.sudo(DOCKER_ROC_MIGRATION).stdout.strip()
        for line in out.splitlines():
            if line.startswith("MIGRATED "):
                info(f"copied roc-server's punch database from Docker volume {line.split()[1]} into podman volume "
                     "roc-server-data (the Docker volume is kept as a backup)")
                remote.sudo("podman run --rm --user root --entrypoint chown -v roc-server-data:/data "
                            "localhost/roc-server:latest -R roc-server:roc-server /data")
            else:
                print(line)

    since = remote.run("date +%s").stdout.strip()
    info(f"starting: {', '.join(to_start)}")
    compose(remote, compose_file, "up -d --no-build --force-recreate", sha, to_start)
    remote.sudo("podman image prune -f >/dev/null", check=False)

    if "lora-server" in to_start:
        verify_lora_server(remote, since, sha if "lora-server" in to_build else None)
    if "roc-server" in to_start:
        verify_roc_server(remote, listen_port(plans["roc-server"].values))
    if "dashboard" in to_start:
        verify_dashboard(remote, listen_port(plans["dashboard"].values, default=8090, key="DASHBOARD_LISTEN"))


def main(argv: list[str] | None = None) -> int:
    # Keep stdout and stderr lines in order when piped (e.g. into a log).
    sys.stdout.reconfigure(line_buffering=True)
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("what", choices=[*COMPOSE_FILES, "esp32-node"],
                        help="which service(s); `all` = all three on this host; "
                             "`esp32-node` = publish node firmware for OTA updates")
    parser.add_argument("host", help="ssh destination, e.g. lora-base-station or pi@raspberrypi.local")
    parser.add_argument("--set", action="append", default=[], metavar="KEY=VALUE",
                        help="change a setting in /etc/lora-server/env (LORA_*), /etc/roc-server/env "
                             "(ROC_SERVER_*) or /etc/dashboard/env (DASHBOARD_*), repeatable, "
                             "e.g. --set LORA_POWER=10")
    parser.add_argument("--dry-run", action="store_true",
                        help="only read and validate the host's config and show what would change")
    args = parser.parse_args(argv)

    services = ["lora-server", "roc-server", "dashboard"] if args.what == "all" else [args.what]
    remote = Remote(args.host)
    try:
        if args.what == "esp32-node":
            if args.set:
                raise DeployError("--set doesn't apply to esp32-node")
            ota_env = OTA_ENV_PATH.read_text() if OTA_ENV_PATH.exists() else None
            return deploy_firmware(remote, dry_run=args.dry_run, ota_env_text=ota_env)
        sets = parse_sets(args.set, services)
        info(f"connecting to {args.host}")
        arch = remote.run("uname -m").stdout.strip()
        sha = git_sha()
        rust_target = RUST_TARGETS.get(arch, "")
        if "lora-server" in services and not rust_target:
            raise DeployError(f"unsupported remote architecture: {arch}")

        # Read both env files even when deploying one service: the other
        # one, if it lives on this host too, is checked for a competition-ID
        # mismatch, and seeds a newly created roc-server env.
        existing = {name: read_remote_file(remote, spec.path) for name, spec in ENV_SPECS.items()}
        if existing["lora-server"] is None and "lora-server" in services:
            legacy = read_remote_file(remote, LEGACY_LORA_ENV)
            if legacy is not None:
                info(f"no {LORA_ENV.path} yet — migrating {LEGACY_LORA_ENV}")
                existing["lora-server"] = legacy

        plans: dict[str, EnvPlan] = {}
        if "lora-server" in services:
            plans["lora-server"] = plan_env(LORA_ENV, existing["lora-server"], sets["lora-server"])
        if "roc-server" in services:
            lora_values = plans["lora-server"].values if "lora-server" in plans else (
                parse_env(existing["lora-server"]) if existing["lora-server"] else {})
            seed = {}
            if lora_values.get("LORA_COMPETITION_ID", PLACEHOLDER_COMPETITION_ID) != PLACEHOLDER_COMPETITION_ID:
                seed["ROC_SERVER_COMPETITION_ID"] = lora_values["LORA_COMPETITION_ID"]
            plans["roc-server"] = plan_env(ROC_ENV, existing["roc-server"], sets["roc-server"], seed)
        if "dashboard" in services:
            plans["dashboard"] = plan_env(DASHBOARD_ENV, existing["dashboard"], sets["dashboard"])

        errors = False
        for plan in plans.values():
            show_env_plan(plan)
            errors |= bool(plan.errors)
        lora_vals = plans["lora-server"].values if "lora-server" in plans else (
            parse_env(existing["lora-server"]) if existing["lora-server"] else None)
        roc_vals = plans["roc-server"].values if "roc-server" in plans else (
            parse_env(existing["roc-server"]) if existing["roc-server"] else None)
        mismatch = competition_id_mismatch(lora_vals, roc_vals)
        if mismatch:
            print(f"error: {mismatch}", file=sys.stderr)
            errors = True
        if errors:
            raise DeployError(f"fix the settings above before deploying (nothing on {args.host} was changed)")

        if args.dry_run:
            info(f"dry run: would deploy {args.what} ({COMPOSE_FILES[args.what]}) version {sha} "
                 f"to {args.host} ({arch}); nothing changed")
            return 0

        remote.authenticate_sudo()
        deploy(remote, args.what, plans, rust_target, sha)
        info(f"deploy complete: {args.what} {sha} on {args.host}")
        if "lora-server" in plans:
            print(f"    watch live traffic: ssh -t {args.host} lora-tui")
        print(f"    logs: ssh {args.host} journalctl -f CONTAINER_NAME=<lora-server|roc-server>")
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
