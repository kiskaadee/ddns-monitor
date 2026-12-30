# ddns-monitor — Roadmap

Intentional future trajectory and completed milestone log. For the current system design, see [ARCHITECTURE.md](ARCHITECTURE.md); for rationale behind key trade-offs, see [docs/adr/](docs/adr/).

---

## Current Direction

`v0.3.0` (`Notifications & Live Readiness`) completes all planned in-repo milestone work. Active focus shifts to live `~/Config` deployment and operational validation outside this repository before introducing additional DDNS providers.

---

## Near Term

No in-repo feature issues are currently queued.

> **Separate track (outside this repository):** Live `~/Config` deployment, `OnFailure` D-Bus/DMS notifications, and the live Cloudflare `--check` smoke test (`RV-06`) are tracked outside `ddns-monitor`.

---

## Medium Term

- [ ] **Non-NixOS / CLI portability polish** (Issue [#20](https://github.com/kiskaadee/ddns-monitor/issues/20)) — Fix bare-filename `state_path`/`history_path` `parent()` handling (`ENOENT`), honor `$XDG_CONFIG_HOME`, add `-V`/`--version`, and evaluate Unix process-group (`setpgid`/`killpg`) timeout cleanup outside systemd cgroups.
- [ ] **`DuckDNSUpdater` plugin** — Class A contract spec verified in [docs/contracts/class-a-duckdns.md](docs/contracts/class-a-duckdns.md); deferred until needed (YAGNI).
- [ ] **`NoIpUpdater` plugin** — Class A contract spec verified in [docs/contracts/class-a-noip.md](docs/contracts/class-a-noip.md); deferred until needed (YAGNI).

---

## Future / Exploratory

- Multi-arch builds (`x86_64-linux` + `aarch64-linux` in `flake.nix`) and static `musl` binaries attached to GitHub Releases for non-NixOS Linux distributions.
- Compile-time Cargo feature flags per provider plugin if the provider count grows.
- Per-subscriber `last_ip` advancement (only if all-or-nothing retries in [ADR-0001](docs/adr/0001-all-or-nothing-last-ip.md) cause real operational noise).
- Cloudflare `zone_id` or `proxied: Option<bool>` overrides (only if required by restricted tokens or declarative proxy management — currently YAGNI per [ADR-0002](docs/adr/0002-cloudflare-zone-only-patch.md)).

---

## Explicitly Out of Scope

- GUI or web API
- IPv6 / `AAAA` record management
- Async networking runtime (synchronous `ureq` fits a oneshot binary)
- Hot config reloading or concurrent provider fan-out
- Embedded database or built-in authentication layer

---

## Completed

### `v0.3: Notifications & Live Readiness` (`v0.3.0`, Milestone 2)
- [x] **2026-12-26** — **Issue [#10](https://github.com/kiskaadee/ddns-monitor/issues/10)** — Bump crate, flake, and NixOS module version strings from `0.1.0` to `0.2.0` and reconcile `ROADMAP.md` (PR [#14](https://github.com/kiskaadee/ddns-monitor/pull/14), `b1244e1`).
- [x] **2026-12-27** — **Issue [#11](https://github.com/kiskaadee/ddns-monitor/issues/11)** — Add desktop-agnostic `on_update_command` argv hook for IP rotation notifications (PR [#15](https://github.com/kiskaadee/ddns-monitor/pull/15), `0aa3690`; [ADR-0004](docs/adr/0004-desktop-agnostic-on-update-hook.md)).
- [x] **2026-12-28** — **Issue [#12](https://github.com/kiskaadee/ddns-monitor/issues/12)** — Migrate `DynuUpdater` to lazy `CredentialSource` resolution, redact query-string secrets, and remove eager `resolve_credential()` (PR [#16](https://github.com/kiskaadee/ddns-monitor/pull/16), `3d9512a`).
- [x] **2026-12-29** — **Issue [#13](https://github.com/kiskaadee/ddns-monitor/issues/13)** — Ship generic non-NixOS systemd service/timer examples and install guide under `contrib/systemd/` (PR [#17](https://github.com/kiskaadee/ddns-monitor/pull/17), `1d34b16`).
- [x] **2026-12-29** — **Issue [#18](https://github.com/kiskaadee/ddns-monitor/issues/18)** — Align `Cargo.toml`, `Cargo.lock`, `pyproject.toml`, `uv.lock`, `flake.nix`, and `nixos/module.nix` versions and metadata to `0.3.0`; derive HTTP `User-Agent` from `CARGO_PKG_VERSION`; fix `$CREDENTIALS_DIRECTORY` guidance and contract doc links; update `ARCHITECTURE.md` and `ROADMAP.md`.

### `v0.2: Cloudflare MVP` (released as `v0.2.0` at `4a3c72c`, closed Milestone 1)
- [x] **2026-12-26** — `CloudflareUpdater` (`zone`-only, minimal `PATCH {"content": ip}`), lazy `CredentialSource` (`Env` / `File` / direct-argv `Command`), `$XDG_STATE_HOME` / `~/.local/state/ddns-monitor/`, `--check`, exit `75` (`EX_TEMPFAIL`), and plain-`nixpkgs` builds (`364bfa5`, `cb81ff7`).
- [x] **2026-12-26** — Baseline `cargo fmt`, GitHub Actions CI (`.github/workflows/ci.yml`), and tracked `.githooks/pre-commit` auto-wired via `flake.nix` (PR [#6](https://github.com/kiskaadee/ddns-monitor/pull/6), `db24e1c`).
- [x] **2026-12-26** — Hardened `credentials_command` (`64 KiB + 1` cap, `mpsc::recv_timeout`, control-char rejection), unified config validation, Cloudflare API parsing (`result: null`, ASCII ID allowlist, non-ASCII token guard, non-transport `ureq` error mapping), and absolute `XDG_STATE_HOME` (PR [#7](https://github.com/kiskaadee/ddns-monitor/pull/7), `b4772e1`).
- [x] **2026-12-26** — Fixed `nixos/module.nix` TOML `null`s, `${provider}-${domain}.secret` `LoadCredential` with collision/character `assertions`, `SuccessExitStatus = [ 75 ]`, `ProtectHome` docs, `nixos-module` `tomllib` flake check, and explicit `--check` output for `dynu` and `subscribers = []` (PR [#8](https://github.com/kiskaadee/ddns-monitor/pull/8), `ab6c112`).
- [x] **2026-12-26** — Aligned `DynuUpdater::name()` to `dynu:<domain>`, added `DDNS_CLOUDFLARE_BASE_URL` seam for `--check` CLI coverage, and hardened test suite to 105 tests (PR [#9](https://github.com/kiskaadee/ddns-monitor/pull/9) / issue [#4](https://github.com/kiskaadee/ddns-monitor/issues/4), `4a3c72c`).

### `v0.1: Core Architecture & Dynu MVP`
- [x] **2026-10-27** — Clean-architecture domain layer, TOML config, `IpMonitorService`, `HttpIpResolver`, atomic JSON state + JSONL history, `DynuUpdater`, CLI composition root, and `nixos/module.nix` (`9ece94c`–`28fac17`).
- [x] **2026-10-29 to 2026-10-30** — `uv`/`pytest` live Class A contract test harness and verified specs for Dynu, DuckDNS, and No-IP (`fd1af2e`–`1126522`).
