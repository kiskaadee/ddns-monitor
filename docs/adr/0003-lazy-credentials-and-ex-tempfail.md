# ADR-0003: Lazy `CredentialSource`, `EX_TEMPFAIL` (`75`), and Plain-`nixpkgs` Builds

- Status: Accepted
- Date: 2026-12-26
- Deciders: Project maintainer

## Context and Problem Statement

Running `ddns-monitor` as a periodic systemd oneshot timer surfaced three operational friction points:
1. Decryption commands (e.g., `sops -d`) should not run every 30 minutes when the WAN IP has not changed.
2. Transient offline/ISP outages should not trigger noisy failed-unit alerts on systemd timers.
3. Downstream NixOS consumers should not have to pull `rust-overlay` just to build the `ddns-monitor` binary.

## Decision Outcome

Chosen options (introduced in `364bfa5` / `cb81ff7`, hardened in PRs `#7` and `#8`):

1. **Lazy `CredentialSource` (`Env` | `File` | direct-argv `Command`)**: `CloudflareUpdater` resolves credentials lazily inside `check()` and `update()`, skipping command execution on `NoChange` cycles. `Command` executes argv directly (no shell) with a 15s `DEFAULT_CREDENTIAL_TIMEOUT`, `64 KiB + 1` stdout bound, `mpsc::recv_timeout` EOF wait, and control-character rejection.
2. **BSD `EX_TEMPFAIL` (`75`) contract**: Normal mode exits `75` when all IP discovery providers fail (`AllProvidersFailed`); `--check` exits `75` when all failing subscribers return `UpdateError::NetworkError`. Configuration/auth/update errors exit `1`. `nixos/module.nix` declares `SuccessExitStatus = [ 75 ]`.
3. **Plain `nixpkgs` package builds**: `packages.${system}.ddns-monitor` and `checks.${system}.cargo-test` use plain `nixpkgs` `rustPlatform.buildRustPackage`; `rust-overlay` is scoped strictly to `devShells.${system}.default`.

## Consequences

- Positive:
  - Avoids unnecessary secret decryption on unchanged IPs (for `cloudflare`).
  - Clean separation between transient offline states (`75`) and actionable misconfigurations/auth failures (`1`).
  - Reproducible, lightweight downstream NixOS builds without requiring `rust-overlay`.
- Negative:
  - ~~`DynuUpdater` still resolves credentials eagerly at startup in `src/main.rs`~~ *(resolved by Amendment 2026-12-28 below)*; `DynuUpdater` still has no remote `--check` (explicitly logged as skipped without resolving credentials).
  - Non-`75` update failures in normal mode still exit `1` to surface persistent provider outages.

## Alternatives Considered

- **Shell-wrapped `credentials_command`**: Rejected to avoid shell-injection risk.
- **Exit `1` for offline outages**: Rejected because systemd timers cannot distinguish brief ISP drops from broken configs.
- **Use `rust-overlay` in `packages` and `checks`**: Rejected to keep downstream NixOS flake evaluation lean.

## Amendment (2026-12-28)

PR `#16` (`3d9512a`, Issue `#12`) extended lazy `CredentialSource` resolution (`DEFAULT_CREDENTIAL_TIMEOUT`, 15s) to `DynuUpdater::update()`, added `redact_secret()` and `map_ureq_error()` for query-parameter secret hygiene and deterministic `ureq` error classification, extracted the shared `resolve_credential_source()` helper in `src/main.rs`, and removed the unused eager `SubscriberConfig::resolve_credential()` helper (`ddc3fde`). Both `cloudflare` and `dynu` now skip credential resolution on `NoChange` cycles, and `dynu` continues to skip credential resolution on `--check`.

## Related Decisions

- [ADR-0001](0001-all-or-nothing-last-ip.md)
- [ADR-0002](0002-cloudflare-zone-only-patch.md)
- [ADR-0004](0004-desktop-agnostic-on-update-hook.md)
