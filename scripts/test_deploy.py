"""Tests for scripts/deploy.py's env-file logic.

    uv run --with pytest pytest scripts/test_deploy.py
"""

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent))

import deploy

VALID = deploy.update_env(deploy.ENV_TEMPLATE, {"LORA_COMPETITION_ID": "test-2026"})


def errors_for(**overrides: str) -> list[str]:
    values = deploy.parse_env(VALID) | overrides
    return deploy.validate_env(values)[0]


def warnings_for(**overrides: str) -> list[str]:
    values = deploy.parse_env(VALID) | overrides
    return deploy.validate_env(values)[1]


def test_template_is_valid_apart_from_placeholder_competition_id():
    errors, warnings = deploy.validate_env(deploy.parse_env(deploy.ENV_TEMPLATE))
    assert len(errors) == 1 and "LORA_COMPETITION_ID" in errors[0]
    assert warnings == []
    assert deploy.validate_env(deploy.parse_env(VALID)) == ([], [])


def test_template_defines_every_required_key():
    assert set(deploy.REQUIRED_KEYS) <= set(deploy.parse_env(deploy.ENV_TEMPLATE))


def test_parse_env_ignores_comments_and_commented_out_keys():
    text = "# comment\nLORA_FREQ=433.92\n#LORA_ROC_HEALTH_URL=http://x\n\n  LORA_SF=11\n"
    assert deploy.parse_env(text) == {"LORA_FREQ": "433.92", "LORA_SF": "11"}


def test_update_env_rewrites_in_place_and_appends_new_keys():
    text = "# keep me\nLORA_FREQ=433\nLORA_SF=11\n"
    out = deploy.update_env(text, {"LORA_FREQ": "433.92", "LORA_CR": "5"})
    assert out == "# keep me\nLORA_FREQ=433.92\nLORA_SF=11\n# Added by scripts/deploy.py\nLORA_CR=5\n"


def test_frequency_in_hz_is_rejected_with_a_hint():
    # The exact mistake made on the Pi on 2026-11-18.
    errors = errors_for(LORA_FREQ="433920000")
    assert len(errors) == 1
    assert "looks like Hz" in errors[0] and "LORA_FREQ=433.92" in errors[0]


def test_whole_mhz_frequency_still_accepted():
    assert errors_for(LORA_FREQ="433") == []


@pytest.mark.parametrize("freq", ["300", "500", "1000", "abc"])
def test_out_of_band_or_garbage_frequency_rejected(freq):
    assert any("LORA_FREQ" in e for e in errors_for(LORA_FREQ=freq))


def test_433_band_edge_and_power_warnings():
    assert any("outside the EU" in w for w in warnings_for(LORA_FREQ="433"))
    assert any("over the EU 10dBm" in w for w in warnings_for(LORA_POWER="20"))
    assert warnings_for(LORA_FREQ="433.92", LORA_POWER="10") == []
    # 868MHz has different rules — no 433-band warnings there.
    assert warnings_for(LORA_FREQ="869.525", LORA_POWER="20") == []


@pytest.mark.parametrize("key,value", [
    ("LORA_SF", "6"), ("LORA_SF", "13"), ("LORA_CR", "9"), ("LORA_POWER", "22"),
    ("LORA_SYNC_WORD", "0x12"), ("LORA_BW_HZ", "100000"), ("LORA_ADDR", "70000"),
])
def test_out_of_range_values_rejected(key, value):
    assert any(key in e for e in errors_for(**{key: value}))


def test_placeholder_or_missing_competition_id_rejected():
    assert any("LORA_COMPETITION_ID" in e for e in errors_for(LORA_COMPETITION_ID="your-competition-id"))
    values = deploy.parse_env(VALID)
    del values["LORA_COMPETITION_ID"]
    assert any("LORA_COMPETITION_ID" in e for e in deploy.validate_env(values)[0])


def test_plan_unchanged_env_is_left_alone():
    plan = deploy.plan_env(VALID, {})
    assert not plan.changed and not plan.created and plan.new_text == VALID


def test_plan_adds_missing_required_keys_and_applies_sets():
    existing = "LORA_FREQ=433\nLORA_POWER=22\nLORA_COMPETITION_ID=test-2026\n"
    plan = deploy.plan_env(existing, {"LORA_FREQ": "433.92", "LORA_POWER": "10"})
    values = deploy.parse_env(plan.new_text)
    assert plan.changed and not plan.created
    assert values["LORA_FREQ"] == "433.92" and values["LORA_POWER"] == "10"
    assert "LORA_SF" in plan.added_keys and values["LORA_SF"] == "11"
    assert plan.errors == []


def test_plan_without_existing_file_uses_template():
    plan = deploy.plan_env(None, {"LORA_COMPETITION_ID": "spring-cup"})
    assert plan.created and plan.changed and plan.errors == []
    assert deploy.parse_env(plan.new_text)["LORA_COMPETITION_ID"] == "spring-cup"


def test_parse_sets_validation():
    assert deploy.parse_sets(["LORA_POWER=10"]) == {"LORA_POWER": "10"}
    with pytest.raises(deploy.DeployError):
        deploy.parse_sets(["LORA_POWER"])
    with pytest.raises(deploy.DeployError):
        deploy.parse_sets(["PATH=/tmp"])
