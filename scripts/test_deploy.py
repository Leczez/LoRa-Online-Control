"""Tests for scripts/deploy.py's env-file logic.

    uv run --with pytest pytest scripts/test_deploy.py
"""

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent))

import deploy

LORA_VALID = deploy.update_env(deploy.LORA_ENV_TEMPLATE, {"LORA_COMPETITION_ID": "test-2026"})
ROC_VALID = deploy.update_env(deploy.ROC_ENV_TEMPLATE, {"ROC_SERVER_COMPETITION_ID": "test-2026"})


def lora_errors(**overrides: str) -> list[str]:
    return deploy.validate_lora_env(deploy.parse_env(LORA_VALID) | overrides)[0]


def lora_warnings(**overrides: str) -> list[str]:
    return deploy.validate_lora_env(deploy.parse_env(LORA_VALID) | overrides)[1]


def roc_errors(**overrides: str) -> list[str]:
    return deploy.validate_roc_env(deploy.parse_env(ROC_VALID) | overrides)[0]


# ── Templates ──


@pytest.mark.parametrize("spec", [deploy.LORA_ENV, deploy.ROC_ENV])
def test_template_is_valid_apart_from_placeholder_competition_id(spec):
    errors, warnings = spec.validate(deploy.parse_env(spec.template))
    assert len(errors) == 1 and "COMPETITION_ID" in errors[0]
    assert warnings == []


def test_filled_in_templates_are_valid():
    assert deploy.validate_lora_env(deploy.parse_env(LORA_VALID)) == ([], [])
    assert deploy.validate_roc_env(deploy.parse_env(ROC_VALID)) == ([], [])


def test_lora_template_defines_every_required_key():
    assert set(deploy.LORA_ENV.required) <= set(deploy.parse_env(deploy.LORA_ENV_TEMPLATE))


def test_templates_point_the_services_at_each_other_on_localhost():
    lora, roc = deploy.parse_env(deploy.LORA_ENV_TEMPLATE), deploy.parse_env(deploy.ROC_ENV_TEMPLATE)
    assert lora["LORA_PUSH_TO"] == "http://127.0.0.1:8080/punches"
    assert roc["ROC_SERVER_LORA_HEALTH_URL"] == "http://127.0.0.1:8081/health"


# ── Parsing / patching ──


def test_parse_env_ignores_comments_and_commented_out_keys():
    text = "# comment\nLORA_FREQ=433.92\n#LORA_ROC_HEALTH_URL=http://x\n\n  LORA_SF=11\n"
    assert deploy.parse_env(text) == {"LORA_FREQ": "433.92", "LORA_SF": "11"}


def test_update_env_rewrites_in_place_and_appends_new_keys():
    text = "# keep me\nLORA_FREQ=433\nLORA_SF=11\n"
    out = deploy.update_env(text, {"LORA_FREQ": "433.92", "LORA_CR": "5"})
    assert out == "# keep me\nLORA_FREQ=433.92\nLORA_SF=11\n# Added by scripts/deploy.py\nLORA_CR=5\n"


# ── lora-server validation ──


def test_frequency_in_hz_is_rejected_with_a_hint():
    # The exact mistake made on the Pi on 2026-11-18.
    errors = lora_errors(LORA_FREQ="433920000")
    assert len(errors) == 1
    assert "looks like Hz" in errors[0] and "LORA_FREQ=433.92" in errors[0]


def test_whole_mhz_frequency_still_accepted():
    assert lora_errors(LORA_FREQ="433") == []


@pytest.mark.parametrize("freq", ["300", "500", "1000", "abc"])
def test_out_of_band_or_garbage_frequency_rejected(freq):
    assert any("LORA_FREQ" in e for e in lora_errors(LORA_FREQ=freq))


def test_433_band_edge_and_power_warnings():
    assert any("outside the EU" in w for w in lora_warnings(LORA_FREQ="433"))
    assert any("over the EU 10dBm" in w for w in lora_warnings(LORA_POWER="20"))
    assert lora_warnings(LORA_FREQ="433.92", LORA_POWER="10") == []
    # 868MHz has different rules — no 433-band warnings there.
    assert lora_warnings(LORA_FREQ="869.525", LORA_POWER="20") == []


@pytest.mark.parametrize("key,value", [
    ("LORA_SF", "6"), ("LORA_SF", "13"), ("LORA_CR", "9"), ("LORA_POWER", "22"),
    ("LORA_SYNC_WORD", "0x12"), ("LORA_BW_HZ", "100000"), ("LORA_ADDR", "70000"),
])
def test_out_of_range_values_rejected(key, value):
    assert any(key in e for e in lora_errors(**{key: value}))


def test_placeholder_or_missing_competition_id_rejected():
    assert any("LORA_COMPETITION_ID" in e for e in lora_errors(LORA_COMPETITION_ID="your-competition-id"))
    values = deploy.parse_env(LORA_VALID)
    del values["LORA_COMPETITION_ID"]
    assert any("LORA_COMPETITION_ID" in e for e in deploy.validate_lora_env(values)[0])


# ── roc-server validation ──


@pytest.mark.parametrize("listen", ["8080", "0.0.0.0:", "0.0.0.0:99999", "host:port"])
def test_roc_bad_listen_rejected(listen):
    assert any("ROC_SERVER_LISTEN" in e for e in roc_errors(ROC_SERVER_LISTEN=listen))


def test_roc_bad_health_url_rejected():
    assert any("HEALTH_URL" in e for e in roc_errors(ROC_SERVER_LORA_HEALTH_URL="127.0.0.1:8081/health"))


def test_roc_placeholder_competition_id_rejected():
    assert any("ROC_SERVER_COMPETITION_ID" in e for e in roc_errors(ROC_SERVER_COMPETITION_ID="your-competition-id"))


def test_listen_port():
    assert deploy.listen_port({"ROC_SERVER_LISTEN": "0.0.0.0:9000"}) == 9000
    assert deploy.listen_port({}) == 8080


# ── Planning ──


def test_plan_unchanged_env_is_left_alone():
    plan = deploy.plan_env(deploy.LORA_ENV, LORA_VALID, {})
    assert not plan.changed and not plan.created and plan.new_text == LORA_VALID


def test_plan_adds_missing_required_keys_and_applies_sets():
    existing = "LORA_FREQ=433\nLORA_POWER=22\nLORA_COMPETITION_ID=test-2026\n"
    plan = deploy.plan_env(deploy.LORA_ENV, existing, {"LORA_FREQ": "433.92", "LORA_POWER": "10"})
    assert plan.changed and not plan.created
    assert plan.values["LORA_FREQ"] == "433.92" and plan.values["LORA_POWER"] == "10"
    assert "LORA_SF" in plan.added_keys and plan.values["LORA_SF"] == "12"
    assert plan.errors == []


def test_plan_without_existing_file_uses_template():
    plan = deploy.plan_env(deploy.LORA_ENV, None, {"LORA_COMPETITION_ID": "spring-cup"})
    assert plan.created and plan.changed and plan.errors == []
    assert plan.values["LORA_COMPETITION_ID"] == "spring-cup"


def test_new_roc_env_is_seeded_but_set_wins():
    seed = {"ROC_SERVER_COMPETITION_ID": "test-2026"}
    plan = deploy.plan_env(deploy.ROC_ENV, None, {}, seed)
    assert plan.created and plan.errors == [] and plan.values["ROC_SERVER_COMPETITION_ID"] == "test-2026"
    plan = deploy.plan_env(deploy.ROC_ENV, None, {"ROC_SERVER_COMPETITION_ID": "spring-cup"}, seed)
    assert plan.values["ROC_SERVER_COMPETITION_ID"] == "spring-cup"


def test_seed_never_touches_an_existing_roc_env():
    existing = deploy.update_env(deploy.ROC_ENV_TEMPLATE, {"ROC_SERVER_COMPETITION_ID": "old-event"})
    plan = deploy.plan_env(deploy.ROC_ENV, existing, {}, {"ROC_SERVER_COMPETITION_ID": "test-2026"})
    assert not plan.changed and plan.values["ROC_SERVER_COMPETITION_ID"] == "old-event"


def test_competition_id_mismatch():
    lora, roc = {"LORA_COMPETITION_ID": "a"}, {"ROC_SERVER_COMPETITION_ID": "b"}
    assert "differ" in deploy.competition_id_mismatch(lora, roc)
    assert deploy.competition_id_mismatch(lora, {"ROC_SERVER_COMPETITION_ID": "a"}) is None
    # The other service isn't on this host: nothing to compare.
    assert deploy.competition_id_mismatch(lora, None) is None


# ── --set ──


def test_parse_sets_routes_by_prefix():
    sets = deploy.parse_sets(["LORA_POWER=10", "ROC_SERVER_LISTEN=0.0.0.0:9000"], ["lora-server", "roc-server"])
    assert sets == {"lora-server": {"LORA_POWER": "10"}, "roc-server": {"ROC_SERVER_LISTEN": "0.0.0.0:9000"}}


def test_parse_sets_rejects_bad_or_out_of_scope_keys():
    with pytest.raises(deploy.DeployError):
        deploy.parse_sets(["LORA_POWER"], ["lora-server"])
    with pytest.raises(deploy.DeployError):
        deploy.parse_sets(["PATH=/tmp"], ["lora-server"])
    with pytest.raises(deploy.DeployError, match="doesn't include"):
        deploy.parse_sets(["ROC_SERVER_LISTEN=0.0.0.0:9000"], ["lora-server"])


# ── Compose files ──


def test_compose_files_exist():
    for name in deploy.COMPOSE_FILES.values():
        assert (deploy.WORKSPACE_ROOT / "compose" / name).is_file()
    assert (deploy.WORKSPACE_ROOT / deploy.LORA_IMAGE_CONTEXT / "Containerfile").is_file()


def test_lora_server_container_uses_the_hosts_time_zone():
    # The beacon sends the base's UTC offset to the nodes, which set SI
    # masters from it: in a UTC container every master would be set wrong.
    compose = (deploy.WORKSPACE_ROOT / "compose" / "lora-server.yml").read_text()
    assert "- /etc/localtime:/etc/localtime:ro" in compose


# ── Dashboard ──


def test_validate_dashboard_env_requires_urls():
    good = deploy.parse_env(deploy.DASHBOARD_ENV_TEMPLATE)
    assert deploy.validate_dashboard_env(good) == ([], [])
    missing = {k: v for k, v in good.items() if k != "DASHBOARD_LORA_URL"}
    assert any("DASHBOARD_LORA_URL" in e for e in deploy.validate_dashboard_env(missing)[0])
    bad = good | {"DASHBOARD_ROC_URL": "127.0.0.1:8080"}
    assert any("DASHBOARD_ROC_URL" in e for e in deploy.validate_dashboard_env(bad)[0])
    assert deploy.validate_dashboard_env(good | {"DASHBOARD_LISTEN": "nope"})[0]


def test_plan_env_dashboard_template():
    plan = deploy.plan_env(deploy.DASHBOARD_ENV, None, {})
    assert plan.created and not plan.errors
    assert plan.values["DASHBOARD_LORA_URL"] == "http://127.0.0.1:8082"
    assert plan.values["DASHBOARD_ROC_URL"] == "http://127.0.0.1:8080"
    assert plan.values["DASHBOARD_LISTEN"] == "0.0.0.0:8090"
    assert "dashboard" in deploy.COMPOSE_FILES and "dashboard/container" in deploy.SYNC_PATHS


def test_listen_port_for_dashboard_key():
    assert deploy.listen_port({"DASHBOARD_LISTEN": "0.0.0.0:9000"}, default=8090, key="DASHBOARD_LISTEN") == 9000
    assert deploy.listen_port({}, default=8090, key="DASHBOARD_LISTEN") == 8090


def test_compose_build_uses_host_network():
    # A running Docker daemon on the host drops forwarded traffic from
    # podman's build bridge (no DNS inside the build), so builds use the
    # host's network directly.
    build = deploy.compose_command("all.yml", "build", "abc123")
    assert "--podman-build-args=--network=host" in build
    assert build.endswith("-f all.yml build")
    up = deploy.compose_command("all.yml", "up -d --no-build --force-recreate", "abc123")
    assert "--podman-build-args" not in up
    assert "GIT_SHA=abc123" in up


# ── Skipping unchanged services ──


def test_fingerprint_follows_file_contents(tmp_path):
    (tmp_path / "a").write_text("one")
    (tmp_path / "b").write_text("two")
    fp = deploy.fingerprint_files(tmp_path, ["a", "b"])
    assert fp == deploy.fingerprint_files(tmp_path, ["b", "a"]), "order of the list doesn't matter"
    (tmp_path / "b").write_text("changed")
    assert deploy.fingerprint_files(tmp_path, ["a", "b"]) != fp
    (tmp_path / "b").write_text("two")
    assert deploy.fingerprint_files(tmp_path, ["a", "b"]) == fp
    # A renamed file with the same content is a different input.
    (tmp_path / "c").write_text("two")
    assert deploy.fingerprint_files(tmp_path, ["a", "c"]) != fp


def test_service_inputs_cover_shared_crates():
    assert "monitor-rules" in deploy.SERVICES["lora-server"].inputs
    assert "sx127x" in deploy.SERVICES["lora-server"].inputs
    assert "monitor-rules" in deploy.SERVICES["dashboard"].inputs
    assert "roc-server" in deploy.SERVICES["roc-server"].inputs
    for name in ("Cargo.lock", "VERSION", "Cross.toml"):
        assert name in deploy.COMMON_INPUTS


def test_service_files_exclude_built_binaries():
    files = deploy.service_files("roc-server")
    assert "roc-server/src/main.rs" in files
    assert "roc-server/container/Containerfile" in files
    assert not any(f.endswith("/container/roc-server") for f in files)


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


def test_parse_remote_images():
    out = "lora-server abc img1 img1 true\nroc-server - img2 - false\n"
    parsed = deploy.parse_remote_images(out)
    assert parsed["lora-server"] == deploy.RemoteImage("abc", "img1", "img1", True)
    assert parsed["roc-server"] == deploy.RemoteImage(None, "img2", None, False)
    assert "dashboard" not in parsed


def test_compose_command_targets_services_and_labels_fingerprints():
    cmd = deploy.compose_command("all.yml", "build", "sha1", services=["roc-server"], fingerprints={"roc-server": "fp9"})
    assert cmd.endswith("-f all.yml build roc-server")
    assert "LOC_FP_ROC_SERVER=fp9" in cmd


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
VER = "/var/lib/lora-server/firmware/esp32-node-{}.version"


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
    cmds = deploy.publish_firmware_commands("/tmp/fw.X", "/var/lib/lora-server/firmware", "pcb-v1")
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
