# systemd Examples (Non-NixOS)

Generic `systemd` service and timer units for running `ddns-monitor` on standard Linux distributions. See [../../README.md](../../README.md) for configuration options, exit codes, and build instructions.

For NixOS hosts, use the bundled module (`nixosModules.default`) documented in the root README instead of these files.

## Files

- `ddns-monitor.service` — `oneshot` system service running `/usr/local/bin/ddns-monitor --config /etc/ddns-monitor/config.toml`
- `ddns-monitor.timer` — timer firing `5min` after boot and every `30min` thereafter (`AccuracySec=1min`, `Persistent=true`)

## System-Wide Installation (`/etc/systemd/system/`)

1. Install the release binary and configuration file:

   ```bash
   sudo install -m 0755 target/release/ddns-monitor /usr/local/bin/ddns-monitor
   sudo install -d -m 0750 /etc/ddns-monitor
   sudo install -m 0600 config.toml /etc/ddns-monitor/config.toml
   ```

2. Copy both unit files into `/etc/systemd/system/`:

   ```bash
   sudo install -m 0644 contrib/systemd/ddns-monitor.service /etc/systemd/system/
   sudo install -m 0644 contrib/systemd/ddns-monitor.timer /etc/systemd/system/
   ```

3. Reload systemd and enable the timer:

   ```bash
   sudo systemctl daemon-reload
   sudo systemctl enable --now ddns-monitor.timer
   ```

4. Verify timer scheduling and service logs:

   ```bash
   systemctl list-timers ddns-monitor.timer
   systemctl status ddns-monitor.timer ddns-monitor.service
   journalctl -u ddns-monitor.service -n 50 --no-pager
   ```

### Notes & Overrides

- **`StateDirectory=ddns-monitor`**: Creates and grants write access to `/var/lib/ddns-monitor` even under `ProtectSystem=strict`, and exposes `STATE_DIRECTORY` to `ddns-monitor` automatically. No extra `ReadWritePaths=` entry is needed.
- **`SuccessExitStatus=75`**: Treats BSD `EX_TEMPFAIL` (`75`) as a clean exit so transient outages (all IP providers failing, or `--check` hitting network/`5xx`/`429` errors) do not trigger noisy failed-unit alerts. Update and configuration failures still exit `1`.
- **`LoadCredential=` via drop-in**: Pass secret files into systemd's credential store without modifying the installed unit file:

  ```bash
  sudo systemctl edit ddns-monitor.service
  ```

  ```ini
  [Service]
  LoadCredential=cloudflare-example.com.secret:/etc/ddns-monitor/cf.secret
  ```

  `ddns-monitor` reads `credentials_file` as a literal filesystem path and executes `credentials_command` directly without a shell, so neither expands `$CREDENTIALS_DIRECTORY`. Reference the literal path in `/etc/ddns-monitor/config.toml` (matching `nixos/module.nix`):

  ```toml
  credentials_file = "/run/credentials/ddns-monitor.service/cloudflare-example.com.secret"
  ```

- **`ProtectHome=true`**: Blocks access to `/root` and `/home`. Executables and key files used by `credentials_command` or `on_update_command` must be referenced by absolute paths outside `/root` and `/home` (systemd runs with a minimal `PATH`), or override `ProtectHome=false` in a drop-in via `sudo systemctl edit ddns-monitor.service`:

  ```ini
  [Service]
  ProtectHome=false
  ```

## User-Level Installation (`~/.config/systemd/user/`)

Unprivileged `systemd --user` managers differ from the system manager in a few important ways:

- They do not provide `network-online.target`, so `After=`/`Wants=network-online.target` are omitted.
- They cannot apply privileged mount sandboxing (`ProtectSystem=strict`, `ProtectHome=true`).
- Configuration lives at `%h/.config/ddns-monitor/config.toml`, and `StateDirectory=ddns-monitor` resolves under `$XDG_STATE_HOME/ddns-monitor` (`~/.local/state/ddns-monitor`).

Create `~/.config/systemd/user/ddns-monitor.service` (adjust `ExecStart=` if the binary is installed elsewhere, e.g. `%h/.local/bin/ddns-monitor`):

```ini
[Unit]
Description=DDNS Smart IP Change Monitor and Updater
Documentation=https://github.com/kiskaadee/ddns-monitor

[Service]
Type=oneshot
ExecStart=/usr/local/bin/ddns-monitor --config %h/.config/ddns-monitor/config.toml
StateDirectory=ddns-monitor
TimeoutStartSec=60
# Why: treat BSD EX_TEMPFAIL (75) as clean on offline/all-provider failures.
SuccessExitStatus=75
NoNewPrivileges=true
```

Reuse `ddns-monitor.timer` unchanged:

```bash
install -d ~/.config/systemd/user
install -m 0644 contrib/systemd/ddns-monitor.timer ~/.config/systemd/user/
```

Enable the timer and allow it to run without an active login session:

```bash
systemctl --user daemon-reload
systemctl --user enable --now ddns-monitor.timer
loginctl enable-linger "$USER"
```

Check status and logs with `systemctl --user list-timers ddns-monitor.timer` and `journalctl --user -u ddns-monitor.service -n 50 --no-pager`.
