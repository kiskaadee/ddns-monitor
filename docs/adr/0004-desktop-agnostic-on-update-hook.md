# ADR-0004: Desktop-Agnostic `on_update_command` Post-Update Hook

- Status: Accepted
- Date: 2026-12-27
- Deciders: Project maintainer

## Context and Problem Statement

When a host's public WAN IPv4 address rotates, workstation and homelab operators often want downstream reactions (e.g., desktop alerts via `notify-send` / D-Bus or webhook calls). Coupling `ddns-monitor` directly to a desktop notification library or HTTP webhook format would bloat the binary, introduce platform/desktop dependencies unsuitable for headless servers, and mix notification failures with DNS update state management (Issue `#11`, PR `#15`, `0aa3690`).

## Decision Outcome

Chosen option: **Optional direct-argv `on_update_command` post-update hook** (exposed in NixOS as `services.ddns-monitor.onUpdateCommand`).

- **Direct argv execution, no shell**: Invoked via `std::process::Command::new(program)` with explicit `args`, avoiding shell-injection risk and quoting fragility across TOML and Nix.
- **Trigger boundary**: Runs only on `RunOutcome::Updated` (never on `NoChange`, `PartialFailure`, `AllFailed`, or `--check`).
- **Environment & stdio isolation**: Passes `DDNS_NEW_IP` and `DDNS_SUBSCRIBER_COUNT`; removes all configured `subscribers[*].credentials_env` variables from the child environment; sets `stdin` and `stdout` to `Stdio::null()` and inherits `stderr` so diagnostics still reach journald or the caller.
- **Bounded timeout**: Enforces `DEFAULT_HOOK_TIMEOUT` (15s) via `try_wait()` polling, killing and reaping the direct child PID on timeout (relying on systemd cgroups to clean up any remaining descendants on oneshot units).
- **Best-effort semantics**: Spawn errors, non-zero exits, wait errors, and timeouts are logged via `log::error!` without altering exit code `0` or reverting persisted `last_ip` / `state.json`.
- **Up-front validation**: Rejects empty argv lists or blank `argv[0]` values in both `AppConfig::validate()` and `nixos/module.nix` assertions.

## Consequences

- Positive:
  - Keeps `ddns-monitor` dependency-light and headless-friendly with zero desktop, D-Bus, or webhook crates.
  - Prevents credential environment variable leakage into hook subprocesses.
  - Prevents hung or failing notification hooks from stalling systemd timers or causing unnecessary DDNS retries on subsequent cycles.
- Negative:
  - Timeout kills only the direct child PID outside systemd cgroups.
  - Under hardened NixOS units (`ProtectHome = true`, minimal `PATH`), hook executables must use absolute paths outside `/root` and `/home` (or override `systemd.services.ddns-monitor.serviceConfig.ProtectHome = lib.mkForce false;`).
  - Failure notifications (`OnFailure=`) remain a systemd-level concern configured outside `ddns-monitor`.

## Alternatives Considered

- **Embedded desktop notification / D-Bus crate (`notify-rust` / `zbus`) or built-in webhook client**: Rejected to avoid dependency bloat and desktop-environment coupling in a headless CLI.
- **Shell-wrapped command string (`sh -c`)**: Rejected due to shell-injection risk and escaping complexity across TOML and Nix.
- **Failing the run or reverting `last_ip` on hook error**: Rejected because DNS updates already succeeded; a broken notification hook should not trigger repeated DDNS updates on every timer cycle.

## Related Decisions

- [ADR-0001](0001-all-or-nothing-last-ip.md)
- [ADR-0003](0003-lazy-credentials-and-ex-tempfail.md)
