fn main() {
    embuild::espidf::sysenv::output();
    emit_version();
    emit_ota_settings();
}

/// Wi-Fi details and lora-server's address for OTA updates, compiled in
/// (see ota.rs): read from the git-ignored `ota.env` (KEY=VALUE lines, `#`
/// comments) or, when a key isn't there, from the environment. Unset keys
/// become empty strings (no SSID = OTA disabled on the node).
fn emit_ota_settings() {
    // OTA_* and the setting defaults a fresh device starts with (all
    // changeable later over Bluetooth): LOC_ROLE (node|gateway), the
    // gateway key, the VPS address and key.
    const KEYS: [&str; 9] = [
        "OTA_WIFI_SSID", "OTA_WIFI_PASS", "OTA_WIFI_SSID2", "OTA_WIFI_PASS2", "OTA_BASE_URL",
        "LOC_ROLE", "LOC_GATEWAY_KEY", "LOC_VPS_URL", "LOC_VPS_KEY",
    ];
    println!("cargo:rerun-if-changed=ota.env");
    let file = std::fs::read_to_string("ota.env").unwrap_or_default();
    let from_file = |key: &str| {
        file.lines()
            .map(str::trim)
            .filter(|l| !l.starts_with('#'))
            .filter_map(|l| l.split_once('='))
            .find(|(k, _)| k.trim() == key)
            .map(|(_, v)| v.trim().to_string())
    };
    for key in KEYS {
        println!("cargo:rerun-if-env-changed={key}");
        let mut value = from_file(key).or_else(|| std::env::var(key).ok()).unwrap_or_default();
        if key == "OTA_BASE_URL" && value.is_empty() {
            value = "http://lora-base-station.local:8080".to_string();
        }
        println!("cargo:rustc-env={key}={value}");
    }
}

/// Embeds SEMVER (from the repo-root VERSION file) and GIT_SHA (from `git
/// describe`), read at runtime via the VERSION const in main.rs — same
/// purpose as lora-server's and roc-server's own build.rs, see either for
/// the full rationale on why VERSION is the source of truth over
/// CARGO_PKG_VERSION. This crate is simpler on the GIT_SHA half: it's
/// flashed by building directly on a dev machine (no cross/Docker container
/// in the way), so .git is always right there and this can just run `git
/// describe` unconditionally.
fn emit_version() {
    let semver = std::fs::read_to_string("../VERSION")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
    println!("cargo:rustc-env=SEMVER={semver}");
    println!("cargo:rerun-if-changed=../VERSION");

    // deploy.py sets GIT_SHA so the image and its published version line
    // agree; without it, ask git (the value then only refreshes when this
    // script reruns).
    println!("cargo:rerun-if-env-changed=GIT_SHA");
    if let Some(sha) = std::env::var("GIT_SHA").ok().filter(|s| !s.is_empty()) {
        println!("cargo:rustc-env=GIT_SHA={sha}");
        return;
    }
    let sha = std::process::Command::new("git")
        .args(["describe", "--always", "--dirty=.dirty", "--abbrev=8"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=GIT_SHA={sha}");
}
