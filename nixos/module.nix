{ config, lib, pkgs, ... }:

let
  cfg = config.services.ddns-monitor;
  tomlFormat = pkgs.formats.toml { };

  # Map subscriber configs to TOML representation.
  # Why: pkgs.formats.toml rejects null values (`unsupported unit type`), so
  # every optional field must be omitted via lib.optionalAttrs when unset.
  subscribersConfig = map (sub: {
    inherit (sub) provider domain;
  } // lib.optionalAttrs (sub.credentialsFile != null) {
    credentials_file = "/run/credentials/ddns-monitor.service/${sub.provider}-${sub.domain}.secret";
  } // lib.optionalAttrs (sub.credentialsEnv != null) {
    credentials_env = sub.credentialsEnv;
  } // lib.optionalAttrs (sub.zone != null) {
    inherit (sub) zone;
  } // lib.optionalAttrs (sub.credentialsCommand != null) {
    credentials_command = sub.credentialsCommand;
  }) cfg.subscribers;

  # Build the declarative TOML configuration file
  configFile = tomlFormat.generate "ddns-monitor-config.toml" ({
    ip_providers = {
      urls = cfg.ipProviders.urls;
      timeout_secs = cfg.ipProviders.timeoutSecs;
    };
    subscribers = subscribersConfig;
  } // lib.optionalAttrs (cfg.onUpdateCommand != null) {
    on_update_command = cfg.onUpdateCommand;
  });

  # Extract subscribers that use credentialsFile for LoadCredential generation and validation.
  # Why: prefix with sub.provider to prevent filename collisions when multiple
  # providers target the same domain.
  credSubscribers = lib.filter (sub: sub.credentialsFile != null) cfg.subscribers;
  credIds = map (sub: "${sub.provider}-${sub.domain}.secret") credSubscribers;
  credentialLoads = map (sub:
    "${sub.provider}-${sub.domain}.secret:${sub.credentialsFile}"
  ) credSubscribers;

in
{
  options.services.ddns-monitor = {
    enable = lib.mkEnableOption "ddns-monitor WAN IP change detector and DDNS updater";

    package = lib.mkOption {
      type = lib.types.package;
      default = pkgs.ddns-monitor or (pkgs.rustPlatform.buildRustPackage {
        pname = "ddns-monitor";
        version = "0.3.0";
        src = ../.;
        cargoLock = {
          lockFile = ../Cargo.lock;
        };
        meta = with lib; {
          description = "Provider-agnostic DDNS monitor with plugin architecture";
          homepage = "https://github.com/kiskaadee/ddns-monitor";
          license = licenses.unlicense;
          mainProgram = "ddns-monitor";
        };
      });
      description = "The ddns-monitor package to use.";
    };

    interval = lib.mkOption {
      type = lib.types.str;
      default = "30min";
      description = "Interval between DDNS monitor executions.";
    };

    onBootSec = lib.mkOption {
      type = lib.types.str;
      default = "5min";
      description = "Delay after system boot before the first execution.";
    };

    ipProviders = {
      urls = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [
          "https://api.ipify.org"
          "https://ifconfig.me/ip"
          "https://icanhazip.com"
        ];
        description = "List of external IP discovery echo endpoints.";
      };

      timeoutSecs = lib.mkOption {
        type = lib.types.int;
        default = 5;
        description = "Timeout in seconds for external IP discovery requests.";
      };
    };

    subscribers = lib.mkOption {
      type = lib.types.listOf (lib.types.submodule {
        options = {
          provider = lib.mkOption {
            type = lib.types.str;
            default = "dynu";
            description = "DDNS provider plugin name (e.g. 'dynu', 'cloudflare').";
          };

          domain = lib.mkOption {
            type = lib.types.str;
            description = "Domain name to update with the new WAN IP.";
          };

          zone = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = "Optional root DNS zone (e.g. 'example.com' for 'ssh.example.com').";
          };

          credentialsFile = lib.mkOption {
            type = lib.types.nullOr lib.types.path;
            default = null;
            description = "Path to the decrypted secret or sops credential file.";
          };

          credentialsEnv = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = "Environment variable name containing the credential.";
          };

          credentialsCommand = lib.mkOption {
            type = lib.types.nullOr (lib.types.listOf lib.types.str);
            default = null;
            description = ''
              Argv command (executed directly, no shell) whose stdout yields the credential.
              Executables must use absolute paths because systemd runs with a minimal PATH.
              Note that ProtectHome = true blocks reading keys under /root or /home; store
              keys outside home directories (e.g. /run/secrets) or override with
              systemd.services.ddns-monitor.serviceConfig.ProtectHome = lib.mkForce false;.
              LoadCredential is auto-generated only for credentialsFile; using LoadCredential
              for a credentialsCommand key requires manually setting
              systemd.services.ddns-monitor.serviceConfig.LoadCredential and referencing
              the literal path /run/credentials/ddns-monitor.service/<name>
              (credentialsCommand runs directly without a shell and does not expand
              environment variables).
            '';
          };
        };
      });
      default = [ ];
      description = "List of dynamic DNS subscribers to notify upon IP change.";
    };

    onUpdateCommand = lib.mkOption {
      type = lib.types.nullOr (lib.types.listOf lib.types.str);
      default = null;
      description = ''
        Optional argv command (executed directly, no shell) invoked after a
        successful WAN IP rotation (`RunOutcome::Updated`).

        The hook receives `DDNS_NEW_IP` and `DDNS_SUBSCRIBER_COUNT` in its
        environment and runs best-effort with a 15-second timeout: spawn errors,
        non-zero exits, and timeouts are logged without failing the run or
        reverting persisted state.

        Executables should use absolute paths because systemd runs with a
        minimal PATH. Note that ProtectHome = true blocks invoking binaries
        under /root or /home; override
        systemd.services.ddns-monitor.serviceConfig.ProtectHome = lib.mkForce false;
        if needed.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = lib.all (sub:
          builtins.match "[^:/[:space:]]+" sub.provider != null
          && builtins.match "[^:/[:space:]]+" sub.domain != null
        ) credSubscribers;
        message = "services.ddns-monitor.subscribers with credentialsFile must have non-empty provider and domain values without ':', '/', or whitespace.";
      }
      {
        assertion = lib.length (lib.unique credIds) == lib.length credIds;
        message = "services.ddns-monitor.subscribers with credentialsFile must have unique LoadCredential IDs (\"\${provider}-\${domain}.secret\").";
      }
      {
        assertion =
          cfg.onUpdateCommand == null
          || (
            cfg.onUpdateCommand != [ ]
            && builtins.match "[[:space:]]*" (builtins.head cfg.onUpdateCommand) == null
          );
        message = "services.ddns-monitor.onUpdateCommand must be null or a non-empty list with a non-blank executable path.";
      }
    ];

    systemd.services.ddns-monitor = {
      description = "DDNS Smart IP Change Monitor and Updater";
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];

      serviceConfig = {
        Type = "oneshot";
        User = "root";
        Group = "root";
        StateDirectory = "ddns-monitor";
        ExecStart = "${cfg.package}/bin/ddns-monitor --config ${configFile}";
        TimeoutSec = 60;
        # Why: normal mode exits 75 (EX_TEMPFAIL) only on AllProvidersFailed (update
        # failures exit 1), and --check exits 75 on all-network/5xx/429 errors;
        # treating 75 as a clean exit prevents noisy failed-unit alerts.
        SuccessExitStatus = [ 75 ];
        LoadCredential = credentialLoads;

        # Hardening
        NoNewPrivileges = true;
        PrivateTmp = true;
        ProtectSystem = "strict";
        # Why: hardened default blocks /root and /home; credentialsCommand reading keys
        # there requires moving keys outside home dirs (e.g. /run/secrets) or overriding
        # ProtectHome = lib.mkForce false;.
        # LoadCredential is auto-generated only for credentialsFile; using LoadCredential
        # for a credentialsCommand key requires manually setting
        # systemd.services.ddns-monitor.serviceConfig.LoadCredential and referencing
        # the literal path /run/credentials/ddns-monitor.service/<name>
        # (credentialsCommand runs directly without a shell and does not expand env vars).
        ProtectHome = true;
        ReadWritePaths = [ "/var/lib/ddns-monitor" ];
      };
    };

    systemd.timers.ddns-monitor = {
      description = "Run ddns-monitor periodically";
      timerConfig = {
        OnBootSec = cfg.onBootSec;
        OnUnitActiveSec = cfg.interval;
        AccuracySec = "1min";
        Persistent = true;
      };
      wantedBy = [ "timers.target" ];
    };
  };
}
