{
  description = "ddns-monitor — provider-agnostic DDNS monitor with plugin architecture";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

    # Pinned Rust toolchain — gives us stable + clippy + rustfmt + rust-analyzer
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, rust-overlay, ... }:
    let
      system = "x86_64-linux";

      pkgs = import nixpkgs {
        inherit system;
        overlays = [ rust-overlay.overlays.default ];
      };

      # Plain nixpkgs without rust-overlay for reproducible downstream builds
      plainPkgs = import nixpkgs {
        inherit system;
      };

      # Pin to stable Rust. Edit the date to roll forward.
      # rustc, cargo, clippy, rustfmt, and rust-analyzer are all included.
      rustToolchain = pkgs.rust-bin.stable.latest.default.override {
        extensions = [ "rust-src" "rust-analyzer" "clippy" "rustfmt" ];
      };

      # ureq bundles rustls — no system OpenSSL or pkg-config needed
      nativeBuildInputs = with pkgs; [ rustToolchain ];
      buildInputs = [ ];

    in
    {
      # ── Development shell ─────────────────────────────────────────────────────
      # Enter with: nix develop
      devShells.${system}.default = pkgs.mkShell {
        inherit nativeBuildInputs buildInputs;

        env = {
          SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
        };

        packages = with pkgs; [
          # Linting & formatting (also available via rustToolchain, listed
          # here for clarity)
          cargo-watch      # cargo watch -x check -- live recompile on save
          cargo-nextest    # faster test runner (drop-in for cargo test)

          # Dependency auditing
          cargo-audit

          # Useful during DDNS API development
          curl
          jq
          dnsutils

          # Contract testing suite
          uv
          (python3.withPackages (ps: with ps; [
            pytest
            dnspython
          ]))
        ];

        shellHook = ''
          if git rev-parse --is-inside-work-tree >/dev/null 2>&1 && [ -d .githooks ]; then
            if [ "$(git config --local --get core.hooksPath 2>/dev/null || true)" != ".githooks" ]; then
              git config --local core.hooksPath .githooks
              echo "  git hooksPath set to .githooks"
            fi
          fi
          echo ""
          echo "  ddns-monitor dev shell"
          echo "  ─────────────────────────────────────────────"
          echo "  rustc   $(rustc --version)"
          echo "  cargo   $(cargo --version)"
          echo ""
          echo "  Useful commands:"
          echo "    cargo build          compile the binary"
          echo "    cargo test           run unit tests"
          echo "    cargo nextest run    run tests with nextest"
          echo "    cargo watch -x check live check on save"
          echo "    cargo audit          scan dependencies for CVEs"
          echo "    cargo clippy         lint"
          echo "    cargo fmt            format"
          echo "    pytest               run contract tests"
          echo ""
        '';
      };

      # ── Package ───────────────────────────────────────────────────────────────
      # Build the binary: nix build
      packages.${system} = rec {
        ddns-monitor = plainPkgs.rustPlatform.buildRustPackage {
          pname = "ddns-monitor";
          version = "0.3.0";
          src = ./.;

          cargoLock = {
            lockFile = ./Cargo.lock;
          };

          meta = with plainPkgs.lib; {
            description = "Provider-agnostic DDNS monitor with plugin architecture";
            homepage = "https://github.com/kiskaadee/ddns-monitor";
            license = licenses.unlicense;
            mainProgram = "ddns-monitor";
            maintainers = [ ];
          };
        };

        default = ddns-monitor;
      };

      # ── NixOS Module ──────────────────────────────────────────────────────────
      nixosModules = rec {
        ddns-monitor = import ./nixos/module.nix;
        default = ddns-monitor;
      };

      # ── Checks ────────────────────────────────────────────────────────────────
      # Run with: nix flake check
      checks.${system} = {
        # cargo test inside a sandbox — proves tests pass without network/fs
        cargo-test = plainPkgs.rustPlatform.buildRustPackage {
          pname = "ddns-monitor-tests";
          version = "0.3.0";
          src = ./.;
          cargoLock = {
            lockFile = ./Cargo.lock;
          };
          doCheck = true;
        };

        # Why: exercise all three credential modes (command + zone, file, env) across
        # nullable TOML fields, and share "example.com" across two providers using
        # credentialsFile to catch LoadCredential / credentials_file filename collisions.
        nixos-module =
          let
            eval = nixpkgs.lib.nixosSystem {
              inherit system;
              modules = [
                self.nixosModules.ddns-monitor
                {
                  boot.loader.grub.enable = false;
                  fileSystems."/" = {
                    device = "none";
                    fsType = "tmpfs";
                  };
                  system.stateVersion = "24.11";

                  services.ddns-monitor = {
                    enable = true;
                    package = self.packages.${system}.ddns-monitor;
                    onUpdateCommand = [
                      "/run/current-system/sw/bin/notify-send"
                      "DDNS Updated"
                    ];
                    subscribers = [
                      {
                        provider = "cloudflare";
                        domain = "ssh.example.com";
                        zone = "example.com";
                        credentialsCommand = [
                          "/run/current-system/sw/bin/sops"
                          "-d"
                          "--extract"
                          "[\"cloudflare\"][\"api_token\"]"
                          "/run/secrets/cf.yaml"
                        ];
                      }
                      {
                        provider = "dynu";
                        domain = "example.com";
                        credentialsFile = "/run/secrets/dynu";
                      }
                      {
                        provider = "cloudflare";
                        domain = "example.com";
                        credentialsFile = "/run/secrets/cf-apex";
                      }
                      {
                        provider = "cloudflare";
                        domain = "env.example.com";
                        credentialsEnv = "CF_API_TOKEN";
                      }
                    ];
                  };
                }
              ];
            };
            svc = eval.config.systemd.services.ddns-monitor.serviceConfig;
            configFlags =
              builtins.filter (x: x == "--config") (plainPkgs.lib.splitString " " svc.ExecStart);
            execMatch = builtins.match ".*--config ([^ ]+).*" svc.ExecStart;
            # Why: builtins.match strips string context, so re-attach only the
            # generated TOML derivation's context to ensure the sandbox realizes
            # configFile without pulling in an unrelated full binary build.
            configCtx = plainPkgs.lib.filterAttrs
              (k: _: plainPkgs.lib.hasSuffix "-ddns-monitor-config.toml.drv" k)
              (builtins.getContext svc.ExecStart);
            configFile =
              if builtins.length configFlags != 1
              then throw "Expected exactly one --config flag in ExecStart: ${svc.ExecStart}"
              else if execMatch == null
              then throw "Could not extract --config path from ExecStart: ${svc.ExecStart}"
              else if builtins.length (builtins.attrNames configCtx) != 1
              then throw "Expected exactly one ddns-monitor-config.toml.drv context in ExecStart: ${svc.ExecStart}"
              else builtins.appendContext (builtins.head execMatch) configCtx;
            hasSuccessExit75 =
              plainPkgs.lib.any (x: toString x == "75") (plainPkgs.lib.toList (svc.SuccessExitStatus or [ ]));
            actualLoadCredentials =
              plainPkgs.lib.sort builtins.lessThan (plainPkgs.lib.toList (svc.LoadCredential or [ ]));
            expectedLoadCredentials = [
              "cloudflare-example.com.secret:/run/secrets/cf-apex"
              "dynu-example.com.secret:/run/secrets/dynu"
            ];
            hasExactLoadCredentials = actualLoadCredentials == expectedLoadCredentials;
            # Why: verify default (onUpdateCommand = null) omits on_update_command from TOML
            # and invalid argv values trigger module assertions without aborting flake eval.
            evalWithOnUpdate = onUpdate:
              nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.ddns-monitor
                  {
                    boot.loader.grub.enable = false;
                    fileSystems."/" = {
                      device = "none";
                      fsType = "tmpfs";
                    };
                    system.stateVersion = "24.11";
                    services.ddns-monitor = {
                      enable = true;
                      package = self.packages.${system}.ddns-monitor;
                      onUpdateCommand = onUpdate;
                      subscribers = [
                        {
                          provider = "cloudflare";
                          domain = "env.example.com";
                          credentialsEnv = "CF_API_TOKEN";
                        }
                      ];
                    };
                  }
                ];
              };
            defaultEval = evalWithOnUpdate null;
            defaultSvc = defaultEval.config.systemd.services.ddns-monitor.serviceConfig;
            defaultExecMatch = builtins.match ".*--config ([^ ]+).*" defaultSvc.ExecStart;
            defaultConfigCtx = plainPkgs.lib.filterAttrs
              (k: _: plainPkgs.lib.hasSuffix "-ddns-monitor-config.toml.drv" k)
              (builtins.getContext defaultSvc.ExecStart);
            defaultConfigFile =
              if defaultExecMatch == null || builtins.length (builtins.attrNames defaultConfigCtx) != 1
              then throw "Could not extract default --config path from ExecStart: ${defaultSvc.ExecStart}"
              else builtins.appendContext (builtins.head defaultExecMatch) defaultConfigCtx;
            assertionFails = onUpdate:
              plainPkgs.lib.any (a: !a.assertion) (evalWithOnUpdate onUpdate).config.assertions;
            invalidOnUpdateRejected =
              assertionFails [ ]
              && assertionFails [ "" ]
              && assertionFails [ "   " ];
          in
          plainPkgs.runCommand "nixos-module-check" { } ''
            set -euo pipefail
            ${plainPkgs.lib.optionalString (!hasSuccessExit75) ''
              echo "FAIL: systemd service SuccessExitStatus does not contain 75" >&2
              exit 1
            ''}
            ${plainPkgs.lib.optionalString (!hasExactLoadCredentials) ''
              echo 'FAIL: systemd service LoadCredential mismatch: got ${builtins.toJSON actualLoadCredentials}, expected ${builtins.toJSON expectedLoadCredentials}' >&2
              exit 1
            ''}
            ${plainPkgs.lib.optionalString (!invalidOnUpdateRejected) ''
              echo "FAIL: invalid onUpdateCommand values ([], [\"\"], [\"   \"]) did not all fail assertions" >&2
              exit 1
            ''}
            ${plainPkgs.python3}/bin/python3 - "${configFile}" "${defaultConfigFile}" <<'PY'
            import sys
            import tomllib

            with open(sys.argv[1], "rb") as f:
                data = tomllib.load(f)
            with open(sys.argv[2], "rb") as f:
                default_data = tomllib.load(f)

            assert "on_update_command" not in default_data, (
                f"expected default config to omit on_update_command, got: {default_data!r}"
            )

            expected = {
                "ip_providers": {
                    "timeout_secs": 5,
                    "urls": [
                        "https://api.ipify.org",
                        "https://ifconfig.me/ip",
                        "https://icanhazip.com",
                    ],
                },
                "on_update_command": [
                    "/run/current-system/sw/bin/notify-send",
                    "DDNS Updated",
                ],
                "subscribers": [
                    {
                        "provider": "cloudflare",
                        "domain": "ssh.example.com",
                        "zone": "example.com",
                        "credentials_command": [
                            "/run/current-system/sw/bin/sops",
                            "-d",
                            "--extract",
                            '["cloudflare"]["api_token"]',
                            "/run/secrets/cf.yaml",
                        ],
                    },
                    {
                        "provider": "dynu",
                        "domain": "example.com",
                        "credentials_file": "/run/credentials/ddns-monitor.service/dynu-example.com.secret",
                    },
                    {
                        "provider": "cloudflare",
                        "domain": "example.com",
                        "credentials_file": "/run/credentials/ddns-monitor.service/cloudflare-example.com.secret",
                    },
                    {
                        "provider": "cloudflare",
                        "domain": "env.example.com",
                        "credentials_env": "CF_API_TOKEN",
                    },
                ],
            }

            assert set(data.keys()) == set(expected.keys()), f"top-level keys mismatch: {data.keys()}"
            assert data["ip_providers"] == expected["ip_providers"], f"ip_providers mismatch: {data['ip_providers']!r}"
            assert data["on_update_command"] == expected["on_update_command"], (
                f"on_update_command mismatch: {data['on_update_command']!r}"
            )
            assert all(type(elem) is str for elem in data["on_update_command"]), (
                f"on_update_command has non-str element: {data['on_update_command']!r}"
            )
            assert len(data["subscribers"]) == len(expected["subscribers"]), (
                f"subscriber count mismatch: {len(data['subscribers'])}"
            )
            for i, (actual, exp) in enumerate(zip(data["subscribers"], expected["subscribers"])):
                assert actual == exp, f"subscriber[{i}] mismatch:\n  got:      {actual!r}\n  expected: {exp!r}"
                for k, v in exp.items():
                    assert type(actual[k]) is type(v), (
                        f"subscriber[{i}][{k}] type mismatch: {type(actual[k])} != {type(v)}"
                    )
                if "credentials_command" in exp:
                    assert all(type(elem) is str for elem in actual["credentials_command"]), (
                        f"subscriber[{i}]['credentials_command'] has non-str element: {actual['credentials_command']!r}"
                    )
            PY
            touch "$out"
          '';
      };
    };
}
