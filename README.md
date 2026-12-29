# ddns-monitor

A provider-agnostic Dynamic DNS monitor written in Rust.

Monitors the machine's public WAN IPv4 address and, when a change is detected, notifies
all configured DDNS provider subscribers. Designed for NixOS workstations/homelabs
and any standard Linux system.

---

## Why this exists

DDNS updaters like `ddclient` couple the IP-detection step to a single provider. When that
provider has an outage, the entire update chain breaks — even though your IP may not have
changed and other providers could accept the update.

`ddns-monitor`:

- Separates **IP discovery** (round-robin across multiple checkers) from **DNS updating**
  (fan-out to multiple DDNS provider plugins).
- Stores the last-known-good IP locally and skips updates when nothing has changed.
- Supports **Cloudflare** (native v4 `PATCH`, preserving per-record `proxied` and `ttl`) and **Dynu**.
- For both **Cloudflare** and **Dynu**, credentials are resolved **lazily** only when an update (or Cloudflare `--check`) actually runs (`env`, `file`, or direct argv `command` — no shell). **Cloudflare** performs remote `--check` verification; **Dynu** has no remote `--check` (skipped with an explicit log message without resolving credentials).
- Exits `75` (`EX_TEMPFAIL`) on transient/offline failures so systemd timers don't scream on brief outages.
- Runs as a systemd oneshot timer or plain cron job, consuming no resources between invocations.

---

## Quick Start (Non-NixOS / Standard Linux)

Build with Cargo (Rust 1.85+, edition 2024; no system OpenSSL required — TLS uses bundled `rustls`):

```bash
cargo build --release
```

Create `~/.config/ddns-monitor/config.toml`:

```toml
# Optional post-update hook (direct argv, no shell). Runs only on successful IP rotation.
on_update_command = ["/usr/bin/notify-send", "DDNS Updated"]

[ip_providers]
urls = [
    "https://api.ipify.org",
    "https://ifconfig.me/ip",
    "https://icanhazip.com",
]
timeout_secs = 5

# Cloudflare via lazy command execution (direct argv, no shell)
[[subscribers]]
provider = "cloudflare"
domain = "ssh.example.com"
zone = "example.com"
credentials_command = ["sops", "-d", "--extract", "[\"cloudflare\"][\"api_token\"]", "/path/to/secrets.yaml"]

# Cloudflare apex record (zone defaults to domain) via environment variable
[[subscribers]]
provider = "cloudflare"
domain = "example.com"
credentials_env = "CF_API_TOKEN"

# Dynu via secret file
[[subscribers]]
provider = "dynu"
domain = "home.dyndns.org"
credentials_file = "/etc/ddns-monitor/dynu.secret"
```

> **Never store plaintext credentials in `config.toml`.** Use `credentials_command`, `credentials_file`, or `credentials_env`.

Optional `on_update_command` is executed directly (argv array, no shell) only when a WAN IP rotation succeeds across all subscribers (`RunOutcome::Updated`). It receives `DDNS_NEW_IP` and `DDNS_SUBSCRIBER_COUNT` in its environment and runs best-effort with a 15-second timeout — spawn errors, non-zero exits, and timeouts are logged without failing the run or reverting persisted state. This keeps desktop notifications (such as `notify-send` / D-Bus) and webhooks outside the core binary.

Verify credentials and DNS records without mutating anything (`--check` performs remote verification for `cloudflare` only; `dynu` is skipped with a log message, and an empty `subscribers = []` list logs that no subscribers are configured and exits `0`):

```bash
./target/release/ddns-monitor --check --config ~/.config/ddns-monitor/config.toml
```

Run once (or schedule via cron / systemd timer):

```cron
*/30 * * * * /usr/local/bin/ddns-monitor --config ~/.config/ddns-monitor/config.toml
```

For systemd, see [contrib/systemd/](contrib/systemd/) for ready-to-copy generic `.service` and `.timer` units mirroring the NixOS hardened defaults, with guides for both system-wide (`/etc/systemd/system/`) and user-level (`~/.config/systemd/user/` with `loginctl enable-linger`) installs.

### Runtime Files & Exit Codes

- **State & history precedence**: explicit `state_path`/`history_path` → `STATE_DIRECTORY` → `$XDG_STATE_HOME/ddns-monitor/` → `$HOME/.local/state/ddns-monitor/` → `/var/lib/ddns-monitor/` (relative `XDG_STATE_HOME` values and blank explicit overrides are ignored).
- **Exit codes**:
  - `0`: Updated, no change, or `--check` passed/skipped/no subscribers configured.
  - `1`: Configuration, authentication, or update failure.
  - `75` (`EX_TEMPFAIL`): All IP providers failed or `--check` hit transient network/5xx/429 errors.

---

## Development

Prerequisites: Nix with flakes enabled (or a local Rust toolchain).

```bash
nix develop        # Enter dev shell (rust-overlay + nextest + audit; enables .githooks)
cargo test         # Run unit and mockito integration tests
nix flake check    # Run sandboxed cargo test and nixos-module check using plain nixpkgs rustPlatform
nix build          # Build release binary
```

Non-NixOS contributors can enable the tracked pre-commit hook (`fmt`, `clippy`, `test`) once per clone:

```bash
git config core.hooksPath .githooks
```

GitHub Actions CI (`.github/workflows/ci.yml`) runs those same three checks automatically on pushes to `main` and pull requests.

Live Class A provider contract tests live under `tests/contracts/` (run via `pytest` in the dev shell with local credentials; see `docs/contracts/`).

---

## Documentation

- [ARCHITECTURE.md](ARCHITECTURE.md) — Current system topology, component responsibilities, runtime boundaries, and invariants.
- [ROADMAP.md](ROADMAP.md) — Active milestone, upcoming work, and completed delivery log.
- [docs/adr/](docs/adr/) — Architectural decision records (`ADR-0001`–`ADR-0004`).
- [docs/contracts/](docs/contracts/) — Verified Class A contract specifications (Dynu, DuckDNS, No-IP).
- [contrib/systemd/](contrib/systemd/) — Generic non-NixOS systemd service/timer examples and installation guide.

---

## Architecture

```text
main.rs (composition root, CLI flags, --check, exit codes)
└── IpMonitorService (orchestration)
    ├── IpResolver        — discovers WAN IPv4 via rotating external checkers
    ├── StateRepository   — persists last-known-good IP as atomic JSON
    ├── DdnsUpdater[]     — fans out to all configured DDNS provider plugins
    │   ├── CloudflareUpdater (v4 GET zone → GET A record → PATCH {"content": ip})
    │   └── DynuUpdater       (Dynu NIC update API)
    └── HistoryRepository — append-only JSONL audit log
```

All infrastructure dependencies (HTTP, filesystem, state, history) sit behind traits and are tested with mocks (`mockito`) and no real network access.

---

## NixOS

Import `nixosModules.default` and configure `services.ddns-monitor`:

- Exposes `zone`, `credentialsFile`, `credentialsEnv`, and `credentialsCommand` on `services.ddns-monitor.subscribers`, plus top-level `onUpdateCommand` (optional argv list emitted as `on_update_command`).
- Uses `StateDirectory = "ddns-monitor"`, `LoadCredential` keyed on `${provider}-${domain}.secret` (when `credentialsFile` is set, avoiding collisions when multiple providers share a domain), and `SuccessExitStatus = [ 75 ]` (matching `EX_TEMPFAIL`).
- Hardens the unit with `ProtectHome = true` by default — `credentialsCommand` and `onUpdateCommand` executables must use absolute paths (systemd runs with a minimal `PATH`), and keys or hook binaries under `/root` or `/home` are blocked by `ProtectHome = true` (move them outside home directories, e.g. `/run/secrets`, or override `systemd.services.ddns-monitor.serviceConfig.ProtectHome = lib.mkForce false;`). Note that `LoadCredential` is auto-generated only for `credentialsFile`; using `LoadCredential` for a `credentialsCommand` key requires manually setting `systemd.services.ddns-monitor.serviceConfig.LoadCredential` and referencing the literal path `/run/credentials/ddns-monitor.service/<name>` (`credentialsCommand` runs directly without a shell and does not expand environment variables).
- Runs as a oneshot systemd timer (`interval = "30min"`, `onBootSec = "5min"` defaults).

---

## Invariants

1. `last_ip` = the IP from the last fully successful fan-out (all subscribers succeeded).
2. Discovering an IP does **not** update `last_ip`.
3. A partial or total update failure leaves `last_ip` unchanged.
4. No DDNS API calls run when the discovered IP matches `last_ip` (both `cloudflare` and `dynu` resolve credentials lazily, so `credentials_command` is skipped on unchanged IPs).
5. Cloudflare `PATCH` sends only `{"content": "<ip>"}`, preserving `proxied` and `ttl`.
6. Cloudflare lookup requires `result.len() == 1` for both zone and `A` record (never auto-creates or guesses).
7. IPv4-only (`AAAA` / IPv6 records are untouched).
