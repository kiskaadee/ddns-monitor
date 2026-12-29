# Architecture

Canonical present-state technical model of `ddns-monitor`. Describes only what exists on `main` today; planned work lives in [ROADMAP.md](ROADMAP.md).

---

## System Overview

`ddns-monitor` is a synchronous, oneshot Rust CLI binary (`edition = "2024"`) that discovers the host's public WAN IPv4 address and fans out updates to configured DDNS provider plugins when the IP changes. It is scheduled externally via a NixOS systemd oneshot timer, standard Linux systemd timer, or cron.

```mermaid
flowchart TD
    CLI["src/main.rs\nComposition Root & CLI"] --> CFG["src/config.rs\nTOML Config & CredentialSource"]
    CLI --> SVC["src/service.rs\nIpMonitorService"]
    SVC --> RES["HttpIpResolver\n(src/infra/http_resolver.rs)"]
    SVC --> STATE["JsonStateRepository\n(src/infra/state_store.rs)"]
    SVC --> HIST["JsonlHistoryRepository\n(src/infra/history_store.rs)"]
    SVC --> CF["CloudflareUpdater\n(src/plugins/cloudflare.rs)"]
    SVC --> DYNU["DynuUpdater\n(src/plugins/dynu.rs)"]
    RES --> ECHO["External IPv4 echo URLs\n(round-robin + fallback)"]
    CF --> CFAPI["Cloudflare v4 API\nGET zone -> GET A -> PATCH content"]
    DYNU --> DYNUAPI["Dynu NIC Update API"]
```

---

## Architectural Principles & Invariants

1. **Decoupled IP discovery and DNS updating**: IP discovery rotates across independent echo endpoints; an outage at a single DDNS provider never blocks discovery or other subscribers.
2. **All-or-nothing `last_ip` advancement**: `last_ip` updates only when *every* configured subscriber succeeds (see [ADR-0001](docs/adr/0001-all-or-nothing-last-ip.md)). Partial or total failures leave `last_ip` unchanged so the next cycle retries.
3. **Discovering an IP never mutates `last_ip`**: Unchanged IPs save only the rotation index and issue zero DDNS API calls.
4. **IPv4-only**: Only public IPv4 addresses (`A` records) are discovered and updated; IPv6/`AAAA` records are untouched.
5. **Cloudflare minimal mutation**: `CloudflareUpdater` requires exact `result.len() == 1` for both zone and `A` record lookups, skips `PATCH` when the IP already matches, and sends only `{"content": "<ip>"}` so existing `proxied` and `ttl` settings stay authoritative in Cloudflare (see [ADR-0002](docs/adr/0002-cloudflare-zone-only-patch.md)).
6. **Secret hygiene**: Credentials are never stored in `config.toml` or echoed in error/log messages across `ConfigError` or `UpdateError`.
7. **Deterministic failure semantics**: Transient offline/all-provider failures exit `75` (`EX_TEMPFAIL`); configuration, auth, and deterministic request/update failures exit `1` (see [ADR-0003](docs/adr/0003-lazy-credentials-and-ex-tempfail.md)).
8. **Desktop-agnostic post-update hook**: `on_update_command` runs as a best-effort external argv command (no shell, 15s timeout) only after `RunOutcome::Updated`, receiving `DDNS_NEW_IP` and `DDNS_SUBSCRIBER_COUNT`. Desktop notifications (e.g. `notify-send` / D-Bus) or webhooks remain external consumers rather than coupling `ddns-monitor` to a desktop environment.

---

## Components & Responsibilities

| Layer / File | Responsibility |
| :--- | :--- |
| `src/main.rs` | Parses CLI flags (`-c`/`--config`, `--check`, `-h`/`--help`), resolves config path (`--config` → `DDNS_CONFIG_PATH` → `./config.toml` → `$HOME/.config/ddns-monitor/config.toml` → `/etc/ddns-monitor/config.toml`), wires `DdnsUpdater` plugins, executes `--check` or `IpMonitorService::run()`, runs best-effort `on_update_command` (after `RunOutcome::Updated`, stripping configured `credentials_env` vars), and maps outcomes to exit codes (`0`, `1`, `75`). |
| `src/config.rs` | Deserializes and validates `AppConfig`, `IpProvidersConfig`, and `SubscriberConfig`; owns `CredentialSource` (`Env`, `File`, direct-argv `Command`), `DEFAULT_CREDENTIAL_TIMEOUT` (15s), `on_update_command`, `DEFAULT_HOOK_TIMEOUT` (15s), and `resolve_data_file` path precedence. |
| `src/domain/models.rs` | Core value types: `MonitorState`, `IpDiscoveryResult`, `HistoryEntry`, `SubscriberResult`. |
| `src/domain/validation.rs` | Public IPv4 validation and round-robin provider rotation index calculation. |
| `src/domain/traits.rs` | Infrastructure boundaries: `IpResolver`, `DdnsUpdater` (with `check()` and default `supports_check() -> bool { false }`), `StateRepository`, and `HistoryRepository`. |
| `src/domain/errors.rs` | Typed `thiserror` enums: `ResolveError`, `UpdateError`, `StateError`, `HistoryError`, `ConfigError`. |
| `src/service.rs` | `IpMonitorService` orchestrating load → discover → compare → fan-out → state/history persistence, returning `RunOutcome` (`NoChange`, `Updated`, `PartialFailure`, `AllFailed`). |
| `src/infra/http_resolver.rs` | Synchronous `ureq` client rotating across `ip_providers.urls` with fallback on HTTP errors or invalid IPs. |
| `src/infra/state_store.rs` | `JsonStateRepository`: atomic temp-file write + rename for `state.json`. |
| `src/infra/history_store.rs` | `JsonlHistoryRepository`: append-only JSONL audit log (`history.jsonl`). |
| `src/plugins/cloudflare.rs` | `CloudflareUpdater` (`name = "cloudflare:<domain>"`, `supports_check() == true`): lazy `CredentialSource` resolution, zone lookup by `zone` (defaulting to `domain`), `A` record lookup, conditional `PATCH {"content": "<ip>"}`. |
| `src/plugins/dynu.rs` | `DynuUpdater` (`name = "dynu:<domain>"`, `supports_check() == false` default): lazy `CredentialSource` resolution inside `update()` via `DEFAULT_CREDENTIAL_TIMEOUT` (15s), direct HTTP call to Dynu NIC update API (`good` / `nochg` / `badauth`), `redact_secret()` query-parameter redaction, and `map_ureq_error()` deterministic config error mapping. |
| `nixos/module.nix` | Declarative NixOS module (`services.ddns-monitor`): generates TOML via `pkgs.formats.toml` using `lib.optionalAttrs`, exposes `onUpdateCommand` (optional argv list emitted as `on_update_command` with non-empty/non-blank head `assertion`), scopes `LoadCredential` as `${provider}-${domain}.secret` with uniqueness and character `assertions`, enables `StateDirectory = "ddns-monitor"`, `SuccessExitStatus = [ 75 ]`, and hardened defaults (`ProtectHome = true`, `ProtectSystem = "strict"`, `PrivateTmp = true`, `NoNewPrivileges = true`). |
| `flake.nix` | Exports `packages.default` / `packages.ddns-monitor` (plain `nixpkgs` `rustPlatform.buildRustPackage`), `nixosModules.{default, ddns-monitor}`, `devShells.default` (`rust-overlay`, `cargo-nextest`, `cargo-audit`, `uv`, `pytest`, `dnspython`), and `checks.x86_64-linux.{cargo-test, nixos-module}`. |
| `contrib/systemd/` | Generic non-NixOS systemd oneshot service/timer examples and install guide (`ddns-monitor.service`, `ddns-monitor.timer`, `README.md`) mirroring `nixos/module.nix` hardening, `StateDirectory=ddns-monitor`, and `SuccessExitStatus=75` defaults. |

---

## Runtime Boundaries

### Configuration & Credentials
- Credential precedence in `SubscriberConfig::credential_source()`: `credentials_env` → `credentials_file` → `credentials_command`. All present fields are validated up front so a blank higher-precedence field cannot silently shadow a fallback.
- `CredentialSource::Command` executes argv directly (no shell), enforces `DEFAULT_CREDENTIAL_TIMEOUT` (15s) decoupled from HTTP `timeout_secs`, caps stdout reads at `64 KiB + 1` bytes (checking the limit before exit status to handle `SIGPIPE`), uses `mpsc::channel` + `recv_timeout` so grandchildren keeping fd 1 open cannot hang past the deadline, rejects empty/`"null"` values and control characters, and never echoes stdout in errors.
- `CredentialSource::Env` and `File` trim surrounding whitespace and reject empty values or embedded control characters without leaking raw values.
- `CloudflareUpdater` additionally rejects non-ASCII Bearer tokens before calling `ureq` (preventing `ureq` 3's `Error::Protocol` from mapping to retryable `NetworkError`).

### Cloudflare API Safety
- `CloudflareListEnvelope::result` is `Option<Vec<T>>` (`#[serde(default = "Option::default")]` to avoid a `T: Default` derive bound): `success: false` with `result: null` preserves `errors[]` via `ProviderRejected`, and `success: true` with null/missing `result` fails as `ProviderRejected`.
- `zone_id` and `record_id` must satisfy the strict ASCII allowlist `[A-Za-z0-9_-]+` before URL path interpolation.
- `ureq::Error::{Http, BadUri, InvalidProxyUrl, RequireHttpsOnly, TlsRequired}` map to `UpdateError::ConfigurationError` (exit `1`); transport errors, HTTP `429`, and `5xx` map to `UpdateError::NetworkError` (exit `75` in `--check`).

### Dynu API Safety
- Because Dynu transmits the credential in the URL query string (`password=...`), `DynuUpdater::map_ureq_error()` maps deterministic `ureq::Error::{Http, BadUri, InvalidProxyUrl, RequireHttpsOnly, TlsRequired}` to `UpdateError::ConfigurationError` with fixed sanitized messages (never echoing raw URIs or query parameters).
- Network errors and unexpected response bodies pass through `DynuUpdater::redact_secret()`, replacing the resolved credential with `[REDACTED]` as defense-in-depth.

### Post-Update Hook
- `on_update_command` (optional `Vec<String>`, validated to be non-empty with non-blank `argv[0]`) runs directly via `std::process::Command` (no shell) only on `RunOutcome::Updated` (never on `NoChange`, `PartialFailure`, `AllFailed`, or `--check`).
- Passes `DDNS_NEW_IP` and `DDNS_SUBSCRIBER_COUNT`; removes every configured `subscribers[*].credentials_env` variable from the child environment; sets `stdin`/`stdout` to `Stdio::null()` and inherits `stderr`.
- Enforces `DEFAULT_HOOK_TIMEOUT` (15s) via `try_wait()` polling, killing and reaping the direct child PID on timeout (systemd cgroups clean up any remaining descendants on oneshot units).
- Strictly best-effort: spawn errors, non-zero exits, wait errors, and timeouts are logged via `log::error!` without altering exit code `0` or reverting persisted `last_ip` / `state.json` (see [ADR-0004](docs/adr/0004-desktop-agnostic-on-update-hook.md)).

### Persistence & Exit Codes
- `resolve_data_file` precedence for `state.json` and `history.jsonl`: non-blank explicit `state_path`/`history_path` → `STATE_DIRECTORY` → absolute `XDG_STATE_HOME/ddns-monitor/` → `$HOME/.local/state/ddns-monitor/` → `/var/lib/ddns-monitor/`. Relative `XDG_STATE_HOME` values and blank explicit overrides are ignored.
- Exit codes:
  - `0`: Updated, no change, or `--check` passed/skipped/no subscribers configured.
  - `1`: Configuration, credential, authentication, or subscriber update failure (`PartialFailure` / `AllFailed`).
  - `75` (`EX_TEMPFAIL`): All IP discovery providers failed in normal mode, or all failing subscribers in `--check` hit `UpdateError::NetworkError`.

### Provider Behavior Matrix

| Provider | Credential Resolution | `--check` Behavior | Updater `name()` |
| :--- | :--- | :--- | :--- |
| `cloudflare` | Lazy (inside `check()` / `update()`) | Remote `GET /zones` + `GET A record` (no `PATCH`) | `cloudflare:<domain>` |
| `dynu` | Lazy (inside `update()` via `DEFAULT_CREDENTIAL_TIMEOUT` (15s)) | Skipped (`supports_check() == false`, no credential resolution) | `dynu:<domain>` |

---

## Testing & CI

- **Rust unit/integration tests** (`src/`, `tests/*.rs`, `cargo test`): 128 tests (2 library unit tests, 1 binary unit test, and 125 integration tests across 8 suites sharing `tests/common/mod.rs`) using `mockito` HTTP boundaries, in-memory fakes, and RAII temp/env guards.
- **Nix flake checks** (`nix flake check -L`): `cargo-test` (sandboxed Rust build/test on plain `nixpkgs`) and `nixos-module` (evaluates `nixos/module.nix` with a 4-subscriber matrix, verifies `SuccessExitStatus`, exact sorted `LoadCredential` entries, validates realized TOML with Python `tomllib`, verifies `onUpdateCommand` both when set and when `null` is omitted, and confirms invalid values `[]`, `[""]`, and `["   "]` trigger module `assertions`).
- **Live contract harness** (`tests/contracts/`, `docs/contracts/`): `uv`/`pytest`/`dnspython` tests documenting verified Class A provider contracts for Dynu, DuckDNS, and No-IP.
- **CI & hooks**: `.github/workflows/ci.yml` (push to `main` + PRs, `Swatinem/rust-cache@v2`) and tracked `.githooks/pre-commit` (auto-wired by `flake.nix` `shellHook`) both run `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test`.

---

## Dependencies

- **Runtime crates** (`Cargo.toml`): `serde`, `serde_json`, `toml` (`0.8`), `jiff`, `ureq` (`3`, `rustls` — no system OpenSSL), `thiserror`, `log`, `env_logger`.
- **Dev crates**: `mockito` (`1`).

---

## Decision Log Index

- [ADR-0001: All-or-Nothing `last_ip` Update Semantics](docs/adr/0001-all-or-nothing-last-ip.md)
- [ADR-0002: Cloudflare `zone`-Only Lookup and Minimal `PATCH` Payload](docs/adr/0002-cloudflare-zone-only-patch.md)
- [ADR-0003: Lazy `CredentialSource`, `EX_TEMPFAIL` (`75`), and Plain-`nixpkgs` Builds](docs/adr/0003-lazy-credentials-and-ex-tempfail.md)
- [ADR-0004: Desktop-Agnostic `on_update_command` Post-Update Hook](docs/adr/0004-desktop-agnostic-on-update-hook.md)
