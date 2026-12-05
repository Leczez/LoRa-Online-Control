# LoRa Online Control

## Versioning: Semantic Versioning 2.0.0

The project follows [SemVer 2.0.0](https://semver.org/spec/v2.0.0.html).

- **One version for everything:** the repo-root `VERSION` file holds
  `MAJOR.MINOR.PATCH` and is the only place it is set. Every binary
  (lora-server, lora-tui, roc-server, dashboard, esp32-node) embeds it via its
  `build.rs` as `<VERSION>+<git sha>[.dirty]` — the `+…` part is SemVer build
  metadata: it identifies the exact build but doesn't count for precedence.
- **While MAJOR is 0 (now):** bump **MINOR** for a new feature or any breaking
  change, **PATCH** for backwards-compatible fixes only. From `1.0.0` on:
  MAJOR = breaking, MINOR = new backwards-compatible feature, PATCH = fix.
- **What counts as breaking here** (the public interface):
  - the LoRa wire protocol, when an already deployed base station or node
    can't handle the new messages (e.g. heartbeats longer than the old
    exact-5-byte check) — note the required deploy order in the commit and in
    `docs/protocols/lora_online_control_protocol.md`;
  - removed or renamed HTTP routes or `/status.json` fields (adding is fine);
  - removed or renamed settings (`LORA_*`, `ROC_SERVER_*`, `DASHBOARD_*`) or
    deploy/compose changes that need manual action on the host.
- **When to bump:** once a change that warrants it is on the branch and before
  it is deployed or flashed, so units in the field can be told apart. Bump in
  its own commit, `chore: bump version to X.Y.Z`, with the reason in the body.
  Not on every commit.
- **Pre-releases** for test builds use a SemVer pre-release suffix, e.g.
  `0.3.0-rc.1` (lower precedence than `0.3.0`).
- **Releases** get a git tag `vX.Y.Z` on the commit that was deployed.
