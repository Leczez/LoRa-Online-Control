"""Tests for scripts/deploy.py.

    uv run --with pytest pytest scripts/test_deploy.py
"""

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent))

import deploy

VALID = deploy.update_env(deploy.LOC_ENV_TEMPLATE, {"LOC_COMPETITION_ID": "test-2026", "LOC_GATEWAY_KEY": "k1"})
GW_VALID = deploy.update_env(deploy.GW_ENV_TEMPLATE, {"LOC_GW_KEY": "k1"})


def errors(**overrides: str) -> list[str]:
    return deploy.validate_loc_env(deploy.parse_env(VALID) | overrides)[0]


def warnings(**overrides: str) -> list[str]:
    return deploy.validate_loc_env(deploy.parse_env(VALID) | overrides)[1]


def gw_errors(**overrides: str) -> list[str]:
    return deploy.validate_gw_env(deploy.parse_env(GW_VALID) | overrides)[0]


def gw_warnings(**overrides: str) -> list[str]:
    return deploy.validate_gw_env(deploy.parse_env(GW_VALID) | overrides)[1]


# ── Template ──


def test_template_is_valid_apart_from_placeholder_competition_id_and_key():
    errs, warns = deploy.validate_loc_env(deploy.parse_env(deploy.LOC_ENV_TEMPLATE))
    assert len(errs) == 2 and any("LOC_COMPETITION_ID" in e for e in errs) and any("LOC_GATEWAY_KEY" in e for e in errs)
    assert warns == []


def test_gateway_template_valid():
    assert deploy.validate_gw_env(deploy.parse_env(GW_VALID)) == ([], [])
    values = deploy.parse_env(deploy.GW_ENV_TEMPLATE)
    assert values["LOC_GW_ADDR"] == "1", "what deployed nodes send to"
    assert values["LOC_GW_SERVER_URL"] == "http://127.0.0.1:8080"
    assert set(deploy.GW_ENV.required) <= set(values)
    assert any("LOC_GW_KEY" in e for e in deploy.validate_gw_env(values)[0])


def test_filled_in_template_is_valid():
    assert deploy.validate_loc_env(deploy.parse_env(VALID)) == ([], [])


def test_template_defines_every_required_key_and_no_removed_one():
    values = deploy.parse_env(deploy.LOC_ENV_TEMPLATE)
    assert set(deploy.LOC_ENV.required) <= set(values)
    assert all(k.startswith("LOC_") for k in values)
    assert values["LOC_LISTEN"] == "0.0.0.0:8080" and values["LOC_LEGACY_LISTEN"] == "0.0.0.0:8082"
    for gone in ("LOC_DEST", "LOC_PUSH_TO", "LOC_RELAY", "LOC_SF", "LOC_RESET_PIN", "LOC_POWER"):
        assert gone not in values, gone


# ── Parsing / patching ──


def test_parse_env_ignores_comments_and_commented_out_keys():
    text = "# comment\nLOC_FREQ=433.92\n#LOC_MONITOR_NODE_WARN_SECS=1\n\n  LOC_SF=11\n"
    assert deploy.parse_env(text) == {"LOC_FREQ": "433.92", "LOC_SF": "11"}


def test_update_env_rewrites_in_place_and_appends_new_keys():
    text = "# keep me\nLOC_FREQ=433\nLOC_SF=11\n"
    out = deploy.update_env(text, {"LOC_FREQ": "433.92", "LOC_CR": "5"})
    assert out == "# keep me\nLOC_FREQ=433.92\nLOC_SF=11\n# Added by scripts/deploy.py\nLOC_CR=5\n"


# ── Gateway radio validation ──


def test_frequency_in_hz_is_rejected_with_a_hint():
    # The exact mistake made on the Pi on 2026-11-18.
    errs = gw_errors(LOC_GW_FREQ="433920000")
    assert len(errs) == 1
    assert "looks like Hz" in errs[0] and "LOC_GW_FREQ=433.92" in errs[0]


def test_whole_mhz_frequency_still_accepted():
    assert gw_errors(LOC_GW_FREQ="433") == []


@pytest.mark.parametrize("freq", ["300", "500", "1000", "abc"])
def test_out_of_band_or_garbage_frequency_rejected(freq):
    assert any("LOC_GW_FREQ" in e for e in gw_errors(LOC_GW_FREQ=freq))


def test_433_band_edge_and_power_gw_warnings():
    assert any("outside the EU" in w for w in gw_warnings(LOC_GW_FREQ="433"))
    assert any("over the EU 10dBm" in w for w in gw_warnings(LOC_GW_POWER="20"))
    assert gw_warnings(LOC_GW_FREQ="433.92", LOC_GW_POWER="10") == []
    assert gw_warnings(LOC_GW_FREQ="869.525", LOC_GW_POWER="20") == []


@pytest.mark.parametrize("key,value", [
    ("LOC_GW_SF", "6"), ("LOC_GW_SF", "13"), ("LOC_GW_CR", "9"), ("LOC_GW_POWER", "22"),
    ("LOC_GW_SYNC_WORD", "0x12"), ("LOC_GW_BW_HZ", "100000"), ("LOC_GW_ADDR", "70000"),
])
def test_out_of_range_values_rejected(key, value):
    assert any(key in e for e in gw_errors(**{key: value}))


def test_placeholder_or_missing_competition_id_rejected():
    assert any("LOC_COMPETITION_ID" in e for e in errors(LOC_COMPETITION_ID="your-competition-id"))
    values = deploy.parse_env(VALID)
    del values["LOC_COMPETITION_ID"]
    assert any("LOC_COMPETITION_ID" in e for e in deploy.validate_loc_env(values)[0])


@pytest.mark.parametrize("listen", ["8080", "0.0.0.0:", "0.0.0.0:99999", "host:port"])
def test_bad_listen_rejected_(listen):
    assert any("LOC_LISTEN" in e for e in errors(LOC_LISTEN=listen))
    assert any("LOC_LEGACY_LISTEN" in e for e in errors(LOC_LEGACY_LISTEN=listen))


def test_legacy_listen_may_be_off():
    assert errors(LOC_LEGACY_LISTEN="") == []


def test_listen_port():
    assert deploy.listen_port({"LOC_LISTEN": "0.0.0.0:9000"}) == 9000
    assert deploy.listen_port({}) == 8080


# ── Planning ──


def test_plan_unchanged_env_is_left_alone():
    plan = deploy.plan_env(deploy.LOC_ENV, VALID, {})
    assert not plan.changed and not plan.created and plan.new_text == VALID


def test_plan_adds_missing_required_keys_and_applies_sets():
    existing = "LOC_GW_FREQ=433\nLOC_GW_POWER=22\nLOC_GW_KEY=k\n"
    plan = deploy.plan_env(deploy.GW_ENV, existing, {"LOC_GW_FREQ": "433.92", "LOC_GW_POWER": "10"})
    assert plan.changed and not plan.created
    assert plan.values["LOC_GW_FREQ"] == "433.92" and plan.values["LOC_GW_POWER"] == "10"
    assert "LOC_GW_SF" in plan.added_keys and plan.values["LOC_GW_SF"] == "12"
    assert plan.errors == []


def test_plan_without_existing_file_uses_template_and_seed():
    plan = deploy.plan_env(deploy.LOC_ENV, None, {"LOC_COMPETITION_ID": "spring-cup"}, {"LOC_GATEWAY_KEY": "k"})
    assert plan.created and plan.changed and plan.errors == []
    assert plan.values["LOC_COMPETITION_ID"] == "spring-cup" and plan.values["LOC_GATEWAY_KEY"] == "k"


# ── Upgrading a 0.4.x host ──

OLD_LORA = """LORA_RESET_PIN=25
LORA_SF=12
LORA_FREQ=433.92
LORA_ADDR=0
LORA_DEST=1
LORA_POWER=14
LORA_HEALTH_LISTEN=0.0.0.0:8081
LORA_ROC_HEALTH_URL=http://127.0.0.1:8080/health
LORA_PUSH_TO=http://127.0.0.1:8080/punches
LORA_COMPETITION_ID=lora-id
LORA_EXPECTED_NODES=10,11
"""
OLD_ROC = "ROC_SERVER_LISTEN=0.0.0.0:8080\nROC_SERVER_LORA_HEALTH_URL=http://127.0.0.1:8081/health\nROC_SERVER_COMPETITION_ID=roc-id\n"
OLD_DASH = "DASHBOARD_LISTEN=0.0.0.0:8090\nDASHBOARD_LORA_URL=http://127.0.0.1:8082\nDASHBOARD_ROC_URL=http://127.0.0.1:8080\nDASHBOARD_NODE_WARN_SECS=200\n"


def test_migrate_env_renames_and_drops():
    values = deploy.parse_env(deploy.migrate_env(OLD_LORA, OLD_ROC, OLD_DASH))
    assert values["LOC_SF"] == "12" and values["LOC_POWER"] == "14" and values["LOC_EXPECTED_NODES"] == "10,11"
    # (0.5.x names: the radio ones then move on to the gateway, below.)
    assert values["LOC_MONITOR_NODE_WARN_SECS"] == "200"
    assert values["LOC_LISTEN"] == "0.0.0.0:8080"
    assert not any(k.startswith(("LORA_", "ROC_SERVER_", "DASHBOARD_")) for k in values)
    for gone in ("LOC_DEST", "LOC_PUSH_TO", "LOC_HEALTH_LISTEN", "LOC_ROC_HEALTH_URL"):
        assert gone not in values
    assert [e for e in deploy.validate_loc_env(values)[0] if "GATEWAY_KEY" not in e] == []


def test_migrate_env_roc_competition_id_wins():
    assert deploy.parse_env(deploy.migrate_env(OLD_LORA, OLD_ROC, None))["LOC_COMPETITION_ID"] == "roc-id"
    assert deploy.parse_env(deploy.migrate_env(OLD_LORA, None, None))["LOC_COMPETITION_ID"] == "lora-id"


def test_refuses_split_hosts():
    assert deploy.split_host_error(OLD_LORA, OLD_ROC, OLD_DASH) is None
    remote_roc = OLD_LORA.replace("http://127.0.0.1:8080/punches", "http://100.64.0.7:8080/punches")
    assert "100.64.0.7" in deploy.split_host_error(remote_roc, None, None)
    remote_lora = OLD_DASH.replace("DASHBOARD_LORA_URL=http://127.0.0.1:8082", "DASHBOARD_LORA_URL=http://pi:8082")
    assert "pi" in deploy.split_host_error(None, OLD_ROC, remote_lora)


# ── --set ──


def test_parse_sets_routes_server_and_gateway():
    assert deploy.parse_sets(["LOC_GW_POWER=10", "LOC_LISTEN=0.0.0.0:9000"]) == (
        {"LOC_LISTEN": "0.0.0.0:9000"}, {"LOC_GW_POWER": "10"})
    with pytest.raises(deploy.DeployError):
        deploy.parse_sets(["LOC_POWER"])
    with pytest.raises(deploy.DeployError, match="LOC_"):
        deploy.parse_sets(["LORA_POWER=10"])
    with pytest.raises(deploy.DeployError, match="LOC_GW_POWER"):
        deploy.parse_sets(["LOC_POWER=10"])


# ── 0.5.x → 0.6.0: radio settings move to the gateway, one shared key ──


def test_migrate_radio_settings_to_gateway():
    server_05 = "LOC_RESET_PIN=25\nLOC_SF=11\nLOC_FREQ=433.92\nLOC_POWER=14\nLOC_BEACON_INTERVAL=30\nLOC_COMPETITION_ID=cup\nLOC_ADDR=0\n"
    server_text, gw_seed = deploy.split_radio_settings(server_05)
    assert gw_seed == {"LOC_GW_RESET_PIN": "25", "LOC_GW_SF": "11", "LOC_GW_FREQ": "433.92", "LOC_GW_POWER": "14",
                       "LOC_GW_BEACON_INTERVAL": "30"}
    left = deploy.parse_env(server_text)
    assert left == {"LOC_COMPETITION_ID": "cup", "LOC_ADDR": "0"}


def test_gateway_key_generated_once_and_matches():
    server, gw = deploy.gateway_keys(None, None)
    assert len(server) >= 32 and server == gw
    assert deploy.gateway_keys("abc", None) == ("abc", "abc")
    assert deploy.gateway_keys("abc", "old") == ("abc", "abc"), "the server's wins"
    assert deploy.gateway_keys(None, "def") == ("def", "def")


# ── Compose and container ──


def test_compose_files_exist_and_old_ones_are_gone():
    for svc in deploy.SERVICES.values():
        assert (deploy.WORKSPACE_ROOT / "compose" / svc.compose_file).is_file()
        assert (deploy.WORKSPACE_ROOT / svc.context / "Containerfile").is_file()
    for old in ("lora-server.yml", "roc-server.yml", "dashboard.yml"):
        assert not (deploy.WORKSPACE_ROOT / "compose" / old).exists()
    assert set(deploy.OLD_CONTAINERS) == {"lora-server", "roc-server", "dashboard"}


@pytest.mark.parametrize("name", ["loc-server", "loc-gateway"])
def test_compose_names_match_deploy(name):
    # deploy.py inspects, removes and reads the journal of each container by name.
    svc = deploy.SERVICES[name]
    compose = (deploy.WORKSPACE_ROOT / "compose" / svc.compose_file).read_text()
    assert f"container_name: {name}\n" in compose
    assert f"image: localhost/{name}:latest" in compose
    assert f"\n  {name}:\n" in compose, "the service"
    assert "\nname: lora-online-control\n" in compose, "the compose project keeps the project's name"


def test_server_compose_needs_no_devices():
    compose = (deploy.WORKSPACE_ROOT / "compose" / "loc-server.yml").read_text()
    assert "privileged" not in compose and "/dev:/dev" not in compose


def test_compose_gateway_mounts():
    compose = (deploy.WORKSPACE_ROOT / "compose" / "loc-gateway.yml").read_text()
    for mount in ("- /dev:/dev", "- /var/lib/loc-gateway:/var/lib/loc-gateway", "- /etc/localtime:/etc/localtime:ro"):
        assert mount in compose, mount
    assert "privileged: true" in compose and "/etc/loc-gateway/env" in compose


def test_compose_mounts():
    compose = (deploy.WORKSPACE_ROOT / "compose" / "loc-server.yml").read_text()
    for mount in (# The beacon sends the base's UTC offset to the nodes, which
                  # set SI masters from it: a UTC container would set them wrong.
                  "- /etc/localtime:/etc/localtime:ro",
                  "- /var/lib/loc-server:/var/lib/loc-server",
                  "- /var/lib/lora-server:/var/lib/lora-server:ro",
                  "- roc-server-data:/var/lib/roc-server-import:ro"):
        assert mount in compose, mount
    assert "/etc/loc-server/env" in compose


def test_ota_example_uses_8080():
    example = (deploy.WORKSPACE_ROOT / "esp32-node" / "ota.env.example").read_text()
    assert "OTA_BASE_URL=http://lora-base-station.local:8080" in example
    assert "lora-base-station.local:8080" in (deploy.WORKSPACE_ROOT / "esp32-node" / "build.rs").read_text()


def test_firmware_dir():
    assert deploy.FIRMWARE_DIR == "/var/lib/loc-server/firmware"


def test_old_firmware_moves_to_the_new_dir():
    # Nodes in the field update right after the upgrade: the published image
    # moves (not copies — it holds the Wi-Fi password) unless one is there.
    script = deploy.MOVE_OLD_FIRMWARE
    assert "/var/lib/lora-server/firmware" in script and deploy.FIRMWARE_DIR in script
    assert f"[ ! -e {deploy.FIRMWARE_DIR} ]" in script and "mv " in script


def test_failed_start_says_how_to_go_back():
    remote = FakeRemote()
    with pytest.raises(deploy.DeployError) as e:
        deploy.verify(remote, "0", None, 8080, timeout_s=0)
    msg = str(e.value)
    assert "podman rm -f loc-server" in msg
    assert "/var/lib/loc-server/loc.db" in msg, "punches since the upgrade live only there"


def test_compose_build_uses_host_network():
    # A running Docker daemon on the host drops forwarded traffic from
    # podman's build bridge (no DNS inside the build), so builds use the
    # host's network directly.
    build = deploy.compose_command("loc-server.yml", "build", "abc123")
    assert "--podman-build-args=--network=host" in build
    assert build.endswith("-f loc-server.yml build")
    up = deploy.compose_command("loc-server.yml", "up -d --no-build --force-recreate", "abc123")
    assert "--podman-build-args" not in up
    assert "GIT_SHA=abc123" in up


# ── Skipping an unchanged service ──


def test_fingerprint_follows_file_contents(tmp_path):
    (tmp_path / "a").write_text("one")
    (tmp_path / "b").write_text("two")
    fp = deploy.fingerprint_files(tmp_path, ["a", "b"])
    assert fp == deploy.fingerprint_files(tmp_path, ["b", "a"]), "order of the list doesn't matter"
    (tmp_path / "b").write_text("changed")
    assert deploy.fingerprint_files(tmp_path, ["a", "b"]) != fp
    (tmp_path / "b").write_text("two")
    assert deploy.fingerprint_files(tmp_path, ["a", "b"]) == fp
    (tmp_path / "c").write_text("two")
    assert deploy.fingerprint_files(tmp_path, ["a", "c"]) != fp


def test_service_inputs_cover_shared_crates():
    assert {"loc-server", "loc-gateway-core", "monitor-rules"} <= set(deploy.SERVICES["loc-server"].inputs)
    assert {"loc-gateway", "loc-gateway-core", "sx127x"} <= set(deploy.SERVICES["loc-gateway"].inputs)
    assert deploy.targets("all") == ["loc-server", "loc-gateway"]
    assert deploy.targets("loc-gateway") == ["loc-gateway"]
    for name in ("Cargo.lock", "VERSION", "Cross.toml"):
        assert name in deploy.COMMON_INPUTS


def test_service_files_exclude_built_binaries():
    files = deploy.service_files("loc-server")
    assert "loc-server/src/main.rs" in files
    assert "loc-server/container/Containerfile" in files
    assert not any(f.endswith(("/container/loc-server", "/container/lora-tui", "/container/lora-server")) for f in files)


def test_decide_action():
    image = deploy.RemoteImage(fingerprint="abc", image_id="img1", container_image="img1", running=True)
    assert deploy.decide_action("abc", image, env_changed=False) == "unchanged"
    assert deploy.decide_action("abc", image, env_changed=True) == "restart"
    stopped = deploy.RemoteImage(fingerprint="abc", image_id="img1", container_image="img1", running=False)
    assert deploy.decide_action("abc", stopped, env_changed=False) == "restart"
    stale = deploy.RemoteImage(fingerprint="abc", image_id="img2", container_image="img1", running=True)
    assert deploy.decide_action("abc", stale, env_changed=False) == "restart"
    assert deploy.decide_action("new", image, env_changed=False) == "build"
    assert deploy.decide_action("abc", None, env_changed=False) == "build"


def test_parse_remote_image():
    assert deploy.parse_remote_image("abc img1 img1 true") == deploy.RemoteImage("abc", "img1", "img1", True)
    assert deploy.parse_remote_image("- img2 - false") == deploy.RemoteImage(None, "img2", None, False)
    assert deploy.parse_remote_image("- - - false") is None


def test_compose_command_labels_fingerprint():
    cmd = deploy.compose_command("loc-server.yml", "build", "sha1", fingerprint="fp9")
    assert cmd.endswith("-f loc-server.yml build")
    assert "LOC_FP=fp9" in cmd


# ── esp32-node firmware publishing (OTA) ────────────────────────────────────

import subprocess


class FakeRemote:
    """Records what deploy_firmware would do on the host."""

    host = "fake"

    def __init__(self, published: dict[str, str] | None = None):
        self.published = published or {}
        self.copies: list[str] = []
        self.files: dict[str, str] = {}
        self.sudo_scripts: list[str] = []

    def run(self, command, *, input=None, check=True, stream=False):
        if command.startswith("if [ -f"):
            path = command.split()[3]
            if path in self.published:
                return subprocess.CompletedProcess(command, 0, self.published[path], "")
            return subprocess.CompletedProcess(command, 3, "", "")
        if command.startswith("mktemp"):
            return subprocess.CompletedProcess(command, 0, "/tmp/fw.X\n", "")
        return subprocess.CompletedProcess(command, 0, "", "")

    def copy(self, local, remote_path):
        self.copies.append(remote_path)

    def write_file(self, content, remote_path):
        self.files[remote_path] = content

    def authenticate_sudo(self):
        pass

    def sudo(self, script, *, stream=False, check=True):
        self.sudo_scripts.append(script)
        return subprocess.CompletedProcess(script, 0, "", "")


ENV = "OTA_WIFI_SSID=home"
VER = "/var/lib/loc-server/firmware/esp32-node-{}.version"


@pytest.fixture
def fixed_version(monkeypatch):
    monkeypatch.setattr(deploy, "git_sha", lambda: "a1b2c3d4")
    monkeypatch.setattr(deploy, "read_version", lambda: "0.4.0")


def test_firmware_version_line():
    line = deploy.firmware_version_line("0.4.0+a1b2c3d4", b"abc", "pcb-v1")
    assert line == "0.4.0+a1b2c3d4 3 ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad pcb-v1\n"


def test_check_ota_env():
    assert any("esp32-node/ota.env" in e for e in deploy.check_ota_env(None))
    assert deploy.check_ota_env("OTA_WIFI_PASS=secret\n") != []
    assert deploy.check_ota_env("# OTA_WIFI_SSID=home\n") != []
    assert deploy.check_ota_env("OTA_WIFI_SSID=home\nOTA_WIFI_PASS=x\n") == []


def test_every_board_built_with_one_sha(fixed_version):
    built = []
    remote = FakeRemote()
    assert deploy.deploy_firmware(remote, dry_run=False, ota_env_text=ENV,
                                  build=lambda sha, board: built.append((sha, board)) or b"abc") == 0
    assert built == [("a1b2c3d4", "proto"), ("a1b2c3d4", "pcb-v1")]
    assert remote.copies == ["/tmp/fw.X/esp32-node-proto.bin", "/tmp/fw.X/esp32-node-pcb-v1.bin"]
    assert remote.files["/tmp/fw.X/esp32-node-pcb-v1.version"] == deploy.firmware_version_line("0.4.0+a1b2c3d4", b"abc", "pcb-v1")


def test_image_larger_than_slot_refused(fixed_version):
    remote = FakeRemote()
    big = {"proto": b"x", "pcb-v1": b"\0" * (deploy.FIRMWARE_SLOT_SIZE + 1)}
    with pytest.raises(deploy.DeployError, match="slot"):
        deploy.deploy_firmware(remote, dry_run=False, ota_env_text=ENV, build=lambda sha, board: big[board])
    assert remote.copies == [] and remote.sudo_scripts == []


def test_missing_wifi_details_refused_before_building():
    built = []
    with pytest.raises(deploy.DeployError, match="OTA_WIFI_SSID"):
        deploy.deploy_firmware(FakeRemote(), dry_run=False, ota_env_text="",
                               build=lambda sha, board: built.append(1) or b"x")
    assert built == []


def test_publish_writes_bin_before_version_via_rename():
    cmds = deploy.publish_firmware_commands("/tmp/fw.X", "/var/lib/loc-server/firmware", "pcb-v1")
    joined = "\n".join(cmds)
    bin_mv = next(i for i, c in enumerate(cmds) if c.startswith("mv") and c.endswith("/esp32-node-pcb-v1.bin"))
    ver_mv = next(i for i, c in enumerate(cmds) if c.startswith("mv") and c.endswith("/esp32-node-pcb-v1.version"))
    assert bin_mv < ver_mv
    assert "install -d" in cmds[0]
    assert "/tmp/fw.X/esp32-node-pcb-v1.bin" in joined and "/tmp/fw.X/esp32-node-pcb-v1.version" in joined


def test_only_changed_boards_are_published(fixed_version):
    proto_line = deploy.firmware_version_line("0.4.0+a1b2c3d4", b"abc", "proto")
    remote = FakeRemote(published={VER.format("proto"): proto_line})
    deploy.deploy_firmware(remote, dry_run=False, ota_env_text=ENV, build=lambda sha, board: b"abc")
    assert remote.copies == ["/tmp/fw.X/esp32-node-pcb-v1.bin"]
    assert len(remote.sudo_scripts) == 1 and "pcb-v1" in remote.sudo_scripts[0] and "esp32-node-proto" not in remote.sudo_scripts[0]

    both = FakeRemote(published={VER.format(b): deploy.firmware_version_line("0.4.0+a1b2c3d4", b"abc", b) for b in deploy.NODE_BOARDS})
    deploy.deploy_firmware(both, dry_run=False, ota_env_text=ENV, build=lambda sha, board: b"abc")
    assert both.copies == [] and both.sudo_scripts == []


def test_esp32_node_is_a_valid_target(monkeypatch, tmp_path):
    env = tmp_path / "ota.env"
    env.write_text("OTA_WIFI_SSID=home\n")
    monkeypatch.setattr(deploy, "OTA_ENV_PATH", env)
    assert deploy.main(["esp32-node", "h", "--dry-run"]) == 0


# ── Planning both settings files on one host ──

SERVER_05 = """LOC_RESET_PIN=25
LOC_SF=11
LOC_FREQ=433.92
LOC_ADDR=0
LOC_POWER=14
LOC_HEARTBEAT_INTERVAL=60
LOC_LISTEN=0.0.0.0:8080
LOC_LEGACY_LISTEN=0.0.0.0:8082
LOC_COMPETITION_ID=cup
"""


def test_plan_envs_upgrades_a_05_host():
    plans = deploy.plan_envs(["loc-server", "loc-gateway"], {"loc-server": SERVER_05, "loc-gateway": None},
                             {}, {}, {})
    server, gw = plans["loc-server"].values, plans["loc-gateway"].values
    assert "LOC_SF" not in server and "LOC_POWER" not in server and server["LOC_COMPETITION_ID"] == "cup"
    assert gw["LOC_GW_SF"] == "11" and gw["LOC_GW_POWER"] == "14" and gw["LOC_GW_ADDR"] == "1"
    assert server["LOC_GATEWAY_KEY"] == gw["LOC_GW_KEY"] and len(gw["LOC_GW_KEY"]) >= 32
    assert plans["loc-server"].errors == [] and plans["loc-gateway"].errors == []
    assert plans["loc-gateway"].warnings == ["LOC_GW_POWER=14dBm is over the EU 10dBm limit in the 433MHz band"]


def test_plan_envs_upgrades_a_04_host():
    plans = deploy.plan_envs(["loc-server", "loc-gateway"], {"loc-server": None, "loc-gateway": None},
                             {"lora-server": OLD_LORA, "roc-server": OLD_ROC, "dashboard": OLD_DASH}, {}, {})
    server, gw = plans["loc-server"].values, plans["loc-gateway"].values
    assert server["LOC_COMPETITION_ID"] == "roc-id" and "LOC_SF" not in server
    assert gw["LOC_GW_SF"] == "12" and gw["LOC_GW_RESET_PIN"] == "25"
    assert server["LOC_GATEWAY_KEY"] == gw["LOC_GW_KEY"]


@pytest.mark.parametrize("services", [["loc-server"], ["loc-gateway"]])
def test_plan_envs_refuses_half_an_upgrade_of_a_05_host(services):
    # Deploying only one of the two would lose the radio settings (server
    # only) or leave the 0.5.x server holding the radio (gateway only).
    with pytest.raises(deploy.DeployError, match="all"):
        deploy.plan_envs(services, {"loc-server": SERVER_05, "loc-gateway": None}, {}, {}, {})


@pytest.mark.parametrize("services", [["loc-server"], ["loc-gateway"]])
def test_plan_envs_refuses_half_an_upgrade_of_a_04_host(services):
    with pytest.raises(deploy.DeployError, match="all"):
        deploy.plan_envs(services, {"loc-server": None, "loc-gateway": None},
                         {"lora-server": OLD_LORA, "roc-server": OLD_ROC, "dashboard": OLD_DASH}, {}, {})


def test_plan_envs_allows_single_targets_once_upgraded():
    both = deploy.plan_envs(["loc-server", "loc-gateway"], {"loc-server": SERVER_05, "loc-gateway": None}, {}, {}, {})
    existing = {"loc-server": both["loc-server"].new_text, "loc-gateway": both["loc-gateway"].new_text}
    assert list(deploy.plan_envs(["loc-server"], existing, {}, {}, {})) == ["loc-server"]
    assert list(deploy.plan_envs(["loc-gateway"], existing, {}, {}, {})) == ["loc-gateway"]


def test_plan_envs_keeps_existing_and_applies_sets():
    server = deploy.update_env(deploy.LOC_ENV_TEMPLATE, {"LOC_COMPETITION_ID": "x", "LOC_GATEWAY_KEY": "kk"})
    gw = deploy.update_env(deploy.GW_ENV_TEMPLATE, {"LOC_GW_KEY": "kk"})
    plans = deploy.plan_envs(["loc-server", "loc-gateway"], {"loc-server": server, "loc-gateway": gw},
                             {}, {}, {"LOC_GW_POWER": "12"})
    assert not plans["loc-server"].changed
    assert plans["loc-gateway"].changed and plans["loc-gateway"].values["LOC_GW_POWER"] == "12"


def test_plan_envs_gateway_only_reads_the_servers_key():
    server = deploy.update_env(deploy.LOC_ENV_TEMPLATE, {"LOC_COMPETITION_ID": "x", "LOC_GATEWAY_KEY": "kk"})
    plans = deploy.plan_envs(["loc-gateway"], {"loc-server": server, "loc-gateway": None}, {}, {}, {})
    assert list(plans) == ["loc-gateway"]
    assert plans["loc-gateway"].values["LOC_GW_KEY"] == "kk"


def test_dry_run_all_on_a_05_host(monkeypatch, capsys):
    class Host(FakeRemote):
        def __init__(self, host):
            super().__init__({"/etc/loc-server/env": SERVER_05})

        def run(self, command, *, input=None, check=True, stream=False):
            if command == "uname -m":
                return subprocess.CompletedProcess(command, 0, "aarch64\n", "")
            return super().run(command, input=input, check=check, stream=stream)

        def close(self):
            pass

    monkeypatch.setattr(deploy, "Remote", Host)
    assert deploy.main(["all", "lora-base-station", "--dry-run"]) == 0
    out = capsys.readouterr().out
    assert "/etc/loc-server/env will change" in out and "-LOC_SF=11" in out
    assert "/etc/loc-gateway/env doesn't exist yet" in out
    assert "would deploy loc-server, loc-gateway" in out


# ---- loc-relay (the VPS relay) ------------------------------------------------

def test_relay_is_a_target_but_not_part_of_all():
    assert "loc-relay" in deploy.TARGETS
    assert deploy.targets("loc-relay") == ["loc-relay"]
    assert deploy.targets("all") == ["loc-server", "loc-gateway"], "the relay is a different host"


def test_relay_service_builds_the_relay():
    s = deploy.SERVICES["loc-relay"]
    assert (s.package, s.binaries, s.compose_file) == ("loc-relay", ("loc-relay",), "loc-relay.yml")
    assert "loc-gateway-core" in s.inputs and "loc-relay" in s.inputs
    assert "loc-relay/container" in deploy.SYNC_PATHS


@pytest.mark.parametrize("domain", ["", "relay.example.org", "not a host", "https://relay.org", "relay.org:443",
                                    "relay.org/x", "203.0.113.7", "-bad.org", "nodots"])
def test_relay_env_rejects_bad_domains(domain):
    errors, _ = deploy.validate_relay_env({"LOC_RELAY_DOMAIN": domain, "LOC_RELAY_LISTEN": "0.0.0.0:8081"})
    assert any("LOC_RELAY_DOMAIN" in e for e in errors), domain


def test_relay_env_accepts_a_real_domain_and_has_defaults():
    plan = deploy.plan_env(deploy.RELAY_ENV, None, {"LOC_RELAY_DOMAIN": "relay.orienteering.example"}, {})
    assert plan.errors == []
    assert plan.values["LOC_RELAY_LISTEN"] == "0.0.0.0:8081"
    assert plan.values["LOC_RELAY_DB"] == "/var/lib/loc-relay/relay.db"
    assert plan.spec.path == "/etc/loc-relay/env"


def test_relay_env_without_a_domain_is_an_error_not_a_placeholder_deploy():
    plan = deploy.plan_env(deploy.RELAY_ENV, None, {}, {})
    assert any("LOC_RELAY_DOMAIN" in e for e in plan.errors)


def test_split_relay_sets():
    relay, rest = deploy.split_relay_sets(["LOC_RELAY_DOMAIN=r.example.org", "LOC_GW_POWER=10", "LOC_ADDR=1"])
    assert relay == {"LOC_RELAY_DOMAIN": "r.example.org"}
    assert rest == ["LOC_GW_POWER=10", "LOC_ADDR=1"]


def test_relay_settings_are_refused_for_other_targets_and_vice_versa():
    with pytest.raises(deploy.DeployError, match="relay"):
        deploy.check_relay_sets("loc-server", {"LOC_RELAY_DOMAIN": "x.org"}, [])
    with pytest.raises(deploy.DeployError, match="loc-relay"):
        deploy.check_relay_sets("loc-relay", {}, ["LOC_ADDR=1"])
    deploy.check_relay_sets("loc-relay", {"LOC_RELAY_DOMAIN": "x.org"}, [])
    deploy.check_relay_sets("loc-server", {}, ["LOC_ADDR=1"])


def test_relay_caddyfile_proxies_to_the_relay():
    text = (deploy.WORKSPACE_ROOT / "loc-relay" / "Caddyfile").read_text()
    assert "{$LOC_RELAY_DOMAIN}" in text
    assert "reverse_proxy loc-relay:8081" in text


def test_relay_compose_publishes_only_caddys_ports():
    text = (deploy.WORKSPACE_ROOT / "compose" / "loc-relay.yml").read_text()
    assert "container_name: loc-relay" in text and "caddy" in text
    for port in ('"80:80"', '"443:443"'):
        assert port in text
    assert "8081:8081" not in text, "the relay itself is never published"
    assert "/etc/loc-relay/Caddyfile" in text and "lora-online-control.fingerprint" in text


def test_loc_relay_url_is_a_local_server_setting_not_a_relay_one():
    relay, rest = deploy.split_relay_sets(["LOC_RELAY_URL=https://relay.example.net", "LOC_RELAY_DOMAIN=r.example.net"])
    assert relay == {"LOC_RELAY_DOMAIN": "r.example.net"}
    assert rest == ["LOC_RELAY_URL=https://relay.example.net"]
    deploy.check_relay_sets("loc-server", {}, rest)  # what docs/relay.md tells the user to run
    server_sets, gw_sets = deploy.parse_sets(rest)
    assert server_sets == {"LOC_RELAY_URL": "https://relay.example.net"} and gw_sets == {}


@pytest.mark.parametrize("url,ok", [("", True), ("https://relay.example.net", True), ("http://10.0.0.5:8081", True),
                                    ("relay.example.net", False), ("ftp://x", False)])
def test_server_env_checks_the_relay_url(url, ok):
    values = {**deploy.parse_env(deploy.LOC_ENV_TEMPLATE), "LOC_COMPETITION_ID": "spring-cup-7f3a", "LOC_GATEWAY_KEY": "k"}
    values["LOC_RELAY_URL"] = url
    errors, _ = deploy.validate_loc_env(values)
    assert (not any("LOC_RELAY_URL" in e for e in errors)) == ok, errors


# ---- the relay behind an existing reverse proxy (Docker Caddy, relay under Podman) ----

def _relay_values(**over):
    base = {"LOC_RELAY_DOMAIN": "relay.orienteering.example", "LOC_RELAY_LISTEN": "0.0.0.0:8081",
            "LOC_RELAY_DB": "/var/lib/loc-relay/relay.db", "LOC_RELAY_PROXY": "bundled"}
    base.update(over)
    return base


def test_relay_proxy_defaults_to_bundled_caddy():
    plan = deploy.plan_env(deploy.RELAY_ENV, None, {"LOC_RELAY_DOMAIN": "relay.orienteering.example"}, {})
    assert plan.errors == [] and plan.values["LOC_RELAY_PROXY"] == "bundled"
    assert deploy.relay_compose_file(plan.values) == "loc-relay.yml"


def test_relay_behind_an_existing_proxy_listens_only_on_a_private_address():
    ok = _relay_values(LOC_RELAY_PROXY="existing", LOC_RELAY_LISTEN="172.18.0.1:8081")
    assert deploy.validate_relay_env(ok)[0] == []
    assert deploy.relay_compose_file(ok) == "loc-relay-behind-proxy.yml"
    for listen in ("0.0.0.0:8081", "[::]:8081", "8.8.8.8:8081", "93.184.216.34:8081", "8081", "172.18.0.1", "172.18.0.1:99999"):
        errors, _ = deploy.validate_relay_env(_relay_values(LOC_RELAY_PROXY="existing", LOC_RELAY_LISTEN=listen))
        assert any("LOC_RELAY_LISTEN" in e for e in errors), listen
    for listen in ("10.0.0.5:8081", "192.168.1.2:9000", "127.0.0.1:8081"):
        assert deploy.validate_relay_env(_relay_values(LOC_RELAY_PROXY="existing", LOC_RELAY_LISTEN=listen))[0] == [], listen


def test_relay_proxy_must_be_a_known_mode():
    errors, _ = deploy.validate_relay_env(_relay_values(LOC_RELAY_PROXY="nginx"))
    assert any("LOC_RELAY_PROXY" in e for e in errors)


def test_relay_caddy_block():
    block = deploy.relay_caddy_block("relay.orienteering.example", "172.18.0.1:8081")
    assert block == "relay.orienteering.example {\n\treverse_proxy 172.18.0.1:8081\n}\n"


def test_behind_proxy_compose_uses_the_host_network_and_publishes_nothing():
    text = (deploy.WORKSPACE_ROOT / "compose" / "loc-relay-behind-proxy.yml").read_text()
    assert "network_mode: host" in text and "container_name: loc-relay" in text
    assert "ports:" not in text, "Docker's firewall drops forwarded traffic into a Podman network: host network instead"
    assert "image: docker.io/library/caddy" not in text, "the proxy is the one that already exists"


def test_verify_relay_reads_the_journal_with_sudo():
    # On a VPS the ssh user usually isn't in the journal group: journalctl must run through sudo.
    import subprocess

    calls = []

    def done(stdout="", code=0):
        return subprocess.CompletedProcess(args="", returncode=code, stdout=stdout, stderr="")

    class FakeRemote:
        host = "vps"

        def run(self, command, **kw):
            calls.append(("run", command))
            if "journalctl" in command:
                return done("")  # a plain user sees nothing
            return done("ok")

        def sudo(self, script, **kw):
            calls.append(("sudo", script))
            if "journalctl" in script:
                return done("[INFO  loc_relay::web] loc-relay listening on 127.0.0.1:8081\n")
            return done("")

    values = {"LOC_RELAY_DOMAIN": "relay.example.net", "LOC_RELAY_PROXY": "existing", "LOC_RELAY_LISTEN": "127.0.0.1:8081"}
    original_sleep = deploy.time.sleep
    deploy.time.sleep = lambda s: None
    try:
        deploy.verify_relay(FakeRemote(), "0", values, timeout_s=5)
    finally:
        deploy.time.sleep = original_sleep
    assert any(kind == "sudo" and "journalctl" in cmd for kind, cmd in calls)
    assert not any(kind == "run" and "journalctl" in cmd for kind, cmd in calls)
