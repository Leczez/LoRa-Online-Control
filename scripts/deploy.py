#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
"""Deploy lora-server and/or roc-server to a Raspberry Pi base station.

    scripts/deploy.py lora-server lora-base-station
    scripts/deploy.py all lora-base-station --set LORA_COMPETITION_ID=spring-cup
    scripts/deploy.py lora-server lora-base-station --dry-run

Asks for the remote sudo password once, up front (or not at all if
passwordless sudo works), and reuses it for every privileged step — over
one shared ssh connection, so your ssh config and host aliases apply as
usual. Before building anything it reads /etc/lora-server/env from the Pi,
adds required keys that are missing, applies --set overrides and validates
the result; nothing on the Pi changes if validation fails. After restarting
lora-server it waits for the radio to come up and fails loudly if it
doesn't.

lora-server: cross-compiled here (via `cross`, podman by default — set
CROSS_CONTAINER_ENGINE=docker to override), copied over, installed as a
systemd service. roc-server: source synced over and built on the Pi with
`docker compose`, as before.
"""

from __future__ import annotations

import argparse
import difflib
import getpass
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass, field
from pathlib import Path

WORKSPACE_ROOT = Path(__file__).resolve().parent.parent

ENV_PATH = "/etc/lora-server/env"
LEGACY_ENV_PATH = "/etc/lora-cli/env"
UNIT_PATH = "/etc/systemd/system/lora-server.service"
ROC_REMOTE_DIR = "/opt/roc-server-src"
PLACEHOLDER_COMPETITION_ID = "your-competition-id"

RUST_TARGETS = {
    "aarch64": "aarch64-unknown-linux-gnu",
    "armv7l": "armv7-unknown-linux-gnueabihf",
    "armhf": "armv7-unknown-linux-gnueabihf",
    "x86_64": "x86_64-unknown-linux-gnu",
}

# Written to the Pi only when it has no env file yet; an existing file is
# never replaced, only patched (missing keys added, --set values applied).
ENV_TEMPLATE = """\
# lora-server configuration
# Edit these values then: sudo systemctl restart lora-server
# (or redeploy with: scripts/deploy.py lora-server <host> --set KEY=VALUE)
LORA_RESET_PIN=25
# SF11 trades bitrate for range (see docs/protocols/lora_online_control_protocol.md,
# "RF Parameters") — must match every field node's own setting exactly, since
# this is commissioning-time only, not remotely changeable: a mismatch means
# the node and base station simply never hear each other.
LORA_SF=11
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
# Uncomment and point at roc-server's own /health to enable the mutual
# reachability check (e.g. http://127.0.0.1:8080/health when roc-server runs
# on this same host). lora-server serves its own /health either way.
#LORA_ROC_HEALTH_URL=http://127.0.0.1:8080/health
# Mandatory — the daemon refuses to start without it. Must equal roc-server's
# --competition-id/ROC_SERVER_COMPETITION_ID and MEOS's Online Input setting.
# Changeable live from the web dashboard or lora-tui's /competitionid.
LORA_COMPETITION_ID=your-competition-id
"""

# Every ${VAR} the unit's ExecStart references must be set in the env file:
# systemd substitutes an unset one with an empty string, which clap treats
# as an explicit empty value and refuses — the daemon then crash-loops.
REQUIRED_KEYS = [
    "LORA_RESET_PIN", "LORA_SF", "LORA_BW_HZ", "LORA_CR", "LORA_SYNC_WORD",
    "LORA_FREQ", "LORA_ADDR", "LORA_DEST", "LORA_POWER", "LORA_HEARTBEAT_INTERVAL",
]

# Optional settings (LORA_ROC_HEALTH_URL, LORA_HEALTH_LISTEN, ...) are left
# out of ExecStart on purpose and read by clap's own `env = "..."` instead,
# which correctly tells "unset" apart from "set to empty".
UNIT_FILE = """\
[Unit]
Description=lora-server (LoRa daemon)
After=multi-user.target

[Service]
RuntimeDirectory=lora-server
EnvironmentFile=/etc/lora-server/env
ExecStart=/usr/local/bin/lora-server \\
  --reset-pin ${LORA_RESET_PIN} \\
  --sf ${LORA_SF} --bw-hz ${LORA_BW_HZ} --cr ${LORA_CR} --sync-word ${LORA_SYNC_WORD} \\
  --freq ${LORA_FREQ} --addr ${LORA_ADDR} --dest ${LORA_DEST} --power ${LORA_POWER} \\
  --heartbeat-interval ${LORA_HEARTBEAT_INTERVAL}
StandardOutput=journal
StandardError=journal
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
"""

# A Pi deployed before the lora-cli -> lora-server rename can still have
# lora-cli.service enabled under its own name; both would then fight over
# the same SPI bus and GPIO pins. Same for a stray lora-cli binary.
LEGACY_CLEANUP = """\
if systemctl list-unit-files lora-cli.service >/dev/null 2>&1; then
    echo "Found old lora-cli.service — stopping and disabling it"
    systemctl stop lora-cli || true
    systemctl disable lora-cli || true
    rm -f /etc/systemd/system/lora-cli.service
    systemctl daemon-reload
fi
if [ -f /usr/local/bin/lora-cli ]; then
    rm -f /usr/local/bin/lora-cli
    echo "Removed old /usr/local/bin/lora-cli"
fi
"""

SUPPORTED_BW_HZ = {7_800, 10_400, 15_600, 20_800, 31_250, 41_700, 62_500, 125_000, 250_000, 500_000}

EU_433_BAND = (433.05, 434.79)
EU_433_MAX_DBM = 10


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


def validate_env(values: dict[str, str]) -> tuple[list[str], list[str]]:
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

    competition_id = values.get("LORA_COMPETITION_ID", "")
    if competition_id in ("", PLACEHOLDER_COMPETITION_ID):
        errors.append("LORA_COMPETITION_ID must be set to a real value (e.g. --set LORA_COMPETITION_ID=spring-cup)")

    return errors, warnings


@dataclass
class EnvPlan:
    new_text: str
    changed: bool
    created: bool
    added_keys: list[str] = field(default_factory=list)
    errors: list[str] = field(default_factory=list)
    warnings: list[str] = field(default_factory=list)


def parse_sets(sets: list[str]) -> dict[str, str]:
    result: dict[str, str] = {}
    for item in sets:
        key, sep, value = item.partition("=")
        if not sep or not ENV_LINE.match(f"{key}={value}"):
            raise DeployError(f"--set {item!r}: expected KEY=VALUE")
        if not key.startswith("LORA_"):
            raise DeployError(f"--set {key}: only LORA_* settings live in {ENV_PATH}")
        result[key] = value
    return result


def plan_env(existing: str | None, sets: dict[str, str]) -> EnvPlan:
    """What /etc/lora-server/env should become. `existing` is None when the
    Pi has no env file yet (the template is used as the starting point)."""
    created = existing is None
    base = ENV_TEMPLATE if existing is None else existing
    present = parse_env(base)
    defaults = parse_env(ENV_TEMPLATE)
    added = [k for k in REQUIRED_KEYS if k not in present and k not in sets]
    updates = {k: defaults[k] for k in added}
    updates.update({k: v for k, v in sets.items() if present.get(k) != v})
    new_text = update_env(base, updates) if updates else base
    errors, warnings = validate_env(parse_env(new_text))
    return EnvPlan(new_text, created or new_text != existing, created, added, errors, warnings)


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
            raise DeployError(f"on {self.host}: `{command}` failed (exit {result.returncode}){': ' + detail if detail else ''}")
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


def read_remote_env(remote: Remote) -> str | None:
    result = remote.run(f"if [ -f {ENV_PATH} ]; then cat {ENV_PATH}; else exit 3; fi", check=False)
    if result.returncode == 0:
        return result.stdout
    if result.returncode != 3:
        raise DeployError(f"could not read {ENV_PATH} on {remote.host}: {result.stderr.strip()}")
    legacy = remote.run(f"cat {LEGACY_ENV_PATH}", check=False)
    if legacy.returncode == 0:
        info(f"no {ENV_PATH} yet — migrating {LEGACY_ENV_PATH}")
        return legacy.stdout
    return None


def show_env_plan(plan: EnvPlan, existing: str | None) -> None:
    if plan.created:
        info(f"{ENV_PATH} doesn't exist yet — it will be created from the template")
    elif plan.changed:
        info(f"{ENV_PATH} will change:")
        diff = difflib.unified_diff((existing or "").splitlines(), plan.new_text.splitlines(),
                                    "current", "new", lineterm="", n=0)
        for line in diff:
            if not line.startswith(("---", "+++", "@@")):
                print(f"    {line}")
    else:
        info(f"{ENV_PATH} is up to date")
    for key in plan.added_keys:
        info(f"adding missing required key {key} with its default")
    for w in plan.warnings:
        warn(w)
    for e in plan.errors:
        print(f"error: {e}", file=sys.stderr)


def cross_build(rust_target: str, sha: str) -> tuple[Path, Path]:
    if shutil.which("cross") is None:
        raise DeployError("`cross` not found — install it with: cargo install cross")
    engine = os.environ.get("CROSS_CONTAINER_ENGINE", "podman")
    if shutil.which(engine) is None:
        raise DeployError(f"container engine '{engine}' not found (needed by cross) — install it or set CROSS_CONTAINER_ENGINE=docker")
    info(f"cross-compiling lora-server + lora-tui for {rust_target} (using {engine})")
    # GIT_SHA is computed here, on the host, because cross builds inside a
    # container that can't see a worktree's real .git — Cross.toml passes it
    # through, lora-server/build.rs reads it.
    env = {**os.environ, "GIT_SHA": sha, "CROSS_CONTAINER_ENGINE": engine}
    result = subprocess.run(["cross", "build", "--release", "-p", "lora-server", "--target", rust_target],
                            cwd=WORKSPACE_ROOT, env=env, check=False)
    if result.returncode != 0:
        raise DeployError("cross build failed")
    target_dir = Path(os.environ.get("CARGO_TARGET_DIR", WORKSPACE_ROOT / "target"))
    bins = (target_dir / rust_target / "release" / "lora-server", target_dir / rust_target / "release" / "lora-tui")
    for b in bins:
        if not b.is_file():
            raise DeployError(f"expected binary not found at {b}")
    return bins


def verify_lora_server(remote: Remote, since_epoch: str, sha: str, timeout_s: int = 30) -> None:
    info("waiting for lora-server to bring up the radio")
    deadline = time.monotonic() + timeout_s
    lines: list[str] = []
    while time.monotonic() < deadline:
        time.sleep(2)
        journal = remote.run(f"journalctl -u lora-server --since @{since_epoch} -o cat --no-pager", check=False)
        lines = [l for l in journal.stdout.splitlines() if l.strip()]
        if any(l.startswith("Error:") for l in lines):
            break
        if any("module ready" in l for l in lines):
            start = next((l for l in lines if "starting on" in l), "")
            for l in lines:
                if "starting on" in l or "module ready" in l:
                    print(f"    {l}")
            if sha not in start:
                warn(f"the running version doesn't look like {sha} — check the line above")
            return
    print("\n".join(f"    {l}" for l in lines[-15:]) or "    (no log output)", file=sys.stderr)
    state = remote.run("systemctl is-active lora-server", check=False).stdout.strip()
    raise DeployError(f"lora-server didn't come up within {timeout_s}s (service state: {state}) — see the log above")


def deploy_lora_server(remote: Remote, plan: EnvPlan, rust_target: str, sha: str) -> None:
    server_bin, tui_bin = cross_build(rust_target, sha)

    info(f"installing binaries on {remote.host}")
    remote.copy(server_bin, "/tmp/lora-server")
    remote.copy(tui_bin, "/tmp/lora-tui")
    remote.sudo("install -m 755 /tmp/lora-server /usr/local/bin/lora-server && "
                "install -m 755 /tmp/lora-tui /usr/local/bin/lora-tui && "
                "rm -f /tmp/lora-server /tmp/lora-tui")
    cleanup = remote.sudo(LEGACY_CLEANUP)
    if cleanup.stdout.strip():
        print(cleanup.stdout.rstrip())

    if plan.changed:
        stamp = time.strftime("%Y%m%d-%H%M%S")
        remote.write_file(plan.new_text, "/tmp/lora-server-env.new")
        remote.sudo(f"mkdir -p /etc/lora-server && "
                    f"if [ -f {ENV_PATH} ]; then cp -p {ENV_PATH} {ENV_PATH}.bak-{stamp}; fi && "
                    f"install -m 644 /tmp/lora-server-env.new {ENV_PATH} && rm -f /tmp/lora-server-env.new")
        info(f"wrote {ENV_PATH}" + ("" if plan.created else f" (previous version saved as {ENV_PATH}.bak-{stamp})"))

    remote.write_file(UNIT_FILE, "/tmp/lora-server.service")
    remote.sudo(f"install -m 644 /tmp/lora-server.service {UNIT_PATH} && rm -f /tmp/lora-server.service && "
                "systemctl daemon-reload && systemctl enable --quiet lora-server")

    since = remote.run("date +%s").stdout.strip()
    info("restarting lora-server")
    remote.sudo("systemctl restart lora-server")
    verify_lora_server(remote, since, sha)


def deploy_roc_server(remote: Remote, sha: str) -> None:
    if remote.run("command -v docker", check=False).returncode != 0:
        raise DeployError(f"docker not found on {remote.host} — install Docker and the compose plugin there first")
    if shutil.which("rsync") is None:
        raise DeployError("rsync not found locally")

    # Built on the Pi from source (roc-server/Dockerfile builds from the repo
    # root, since it's a Cargo workspace member), so only the workspace
    # crates are synced. .git is excluded, hence GIT_SHA passed in by hand.
    user = remote.run("whoami").stdout.strip()
    remote.sudo(f"mkdir -p {ROC_REMOTE_DIR} && chown {shlex.quote(user)} {ROC_REMOTE_DIR}")
    info(f"syncing roc-server source to {remote.host}:{ROC_REMOTE_DIR}")
    sources = [str(WORKSPACE_ROOT / p) for p in ("Cargo.toml", "Cargo.lock", "VERSION", "sx127x", "lora-server", "roc-server")]
    rsync = subprocess.run(["rsync", "-az", "--delete", "--exclude", "target", "--exclude", ".git",
                            "-e", shlex.join(["ssh", *remote.ssh_opts]),
                            *sources, f"{remote.host}:{ROC_REMOTE_DIR}/"], check=False)
    if rsync.returncode != 0:
        raise DeployError("rsync failed")

    info("building and (re)starting roc-server with docker compose (this takes a while on a Pi)")
    q = shlex.quote(sha)
    remote.sudo(f"cd {ROC_REMOTE_DIR}/roc-server && "
                f"if docker compose version >/dev/null 2>&1; then env GIT_SHA={q} docker compose up -d --build; "
                f"else env GIT_SHA={q} docker-compose up -d --build; fi", stream=True)

    info("waiting for roc-server's /health")
    for _ in range(30):
        if remote.run("curl -fsS http://127.0.0.1:8080/health", check=False).returncode == 0:
            info("roc-server is up on port 8080")
            return
        time.sleep(2)
    raise DeployError(f"roc-server didn't answer on :8080/health within 60s — check: "
                      f"ssh {remote.host} 'cd {ROC_REMOTE_DIR}/roc-server && sudo docker compose logs'")


def main(argv: list[str] | None = None) -> int:
    # Keep stdout and stderr lines in order when piped (e.g. into a log).
    sys.stdout.reconfigure(line_buffering=True)
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("what", choices=["lora-server", "roc-server", "all"])
    parser.add_argument("host", help="ssh destination, e.g. lora-base-station or pi@raspberrypi.local")
    parser.add_argument("--set", action="append", default=[], metavar="KEY=VALUE",
                        help=f"change a setting in {ENV_PATH} (repeatable), e.g. --set LORA_POWER=10")
    parser.add_argument("--dry-run", action="store_true",
                        help="only read and validate the Pi's config and show what would change")
    args = parser.parse_args(argv)

    do_lora = args.what in ("lora-server", "all")
    do_roc = args.what in ("roc-server", "all")
    if args.set and not do_lora:
        parser.error("--set only applies to lora-server")

    remote = Remote(args.host)
    try:
        sets = parse_sets(args.set)
        info(f"connecting to {args.host}")
        arch = remote.run("uname -m").stdout.strip()
        sha = git_sha()

        plan = None
        rust_target = ""
        if do_lora:
            rust_target = RUST_TARGETS.get(arch, "")
            if not rust_target:
                raise DeployError(f"unsupported remote architecture: {arch}")
            existing = read_remote_env(remote)
            plan = plan_env(existing, sets)
            show_env_plan(plan, existing)
            if plan.errors:
                raise DeployError(f"fix the settings above before deploying (nothing on {args.host} was changed)")

        if args.dry_run:
            info(f"dry run: would deploy {args.what} version {sha} to {args.host} ({arch}); nothing changed")
            return 0

        remote.authenticate_sudo()
        if do_lora:
            deploy_lora_server(remote, plan, rust_target, sha)
        if do_roc:
            deploy_roc_server(remote, sha)
        info(f"deploy complete: {args.what} {sha} on {args.host}")
        if do_lora:
            print(f"    watch live traffic: ssh {args.host} lora-tui")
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
