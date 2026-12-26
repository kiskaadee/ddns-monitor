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
          version = "0.1.0";
          src = ./.;

          cargoLock = {
            lockFile = ./Cargo.lock;
          };

          meta = with plainPkgs.lib; {
            description = "Provider-agnostic DDNS monitor with plugin architecture";
            license = licenses.unlicense;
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
          version = "0.1.0";
          src = ./.;
          cargoLock = {
            lockFile = ./Cargo.lock;
          };
          doCheck = true;
        };

        # Why: exercise all three credential modes (command + zone, file, env) across
        # nullable TOML fields, and share "example.com" across two providers to catch
        # LoadCredential / credentials_file filename collisions.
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
                        credentialsEnv = "CF_API_TOKEN";
                      }
                    ];
                  };
                }
              ];
            };
            svc = eval.config.systemd.services.ddns-monitor.serviceConfig;
            execMatch = builtins.match ".*--config ([^ ]+).*" svc.ExecStart;
            # Why: builtins.match strips string context, so re-attach only the
            # generated TOML derivation's context to ensure the sandbox realizes
            # configFile without pulling in an unrelated full binary build.
            configCtx = plainPkgs.lib.filterAttrs
              (k: _: plainPkgs.lib.hasSuffix "-ddns-monitor-config.toml.drv" k)
              (builtins.getContext svc.ExecStart);
            configFile =
              if execMatch == null
              then throw "Could not extract --config path from ExecStart: ${svc.ExecStart}"
              else if configCtx == { }
              then throw "Could not find ddns-monitor-config.toml.drv context in ExecStart: ${svc.ExecStart}"
              else builtins.appendContext (builtins.head execMatch) configCtx;
            hasSuccessExit75 =
              plainPkgs.lib.any (x: toString x == "75") (plainPkgs.lib.toList (svc.SuccessExitStatus or [ ]));
            hasLoadCredential =
              builtins.elem
                "dynu-example.com.secret:/run/secrets/dynu"
                (plainPkgs.lib.toList (svc.LoadCredential or [ ]));
          in
          plainPkgs.runCommand "nixos-module-check" { } ''
            set -euo pipefail
            ${plainPkgs.lib.optionalString (!hasSuccessExit75) ''
              echo "FAIL: systemd service SuccessExitStatus does not contain 75" >&2
              exit 1
            ''}
            ${plainPkgs.lib.optionalString (!hasLoadCredential) ''
              echo "FAIL: systemd service LoadCredential does not contain dynu-example.com.secret:/run/secrets/dynu" >&2
              exit 1
            ''}
            grep -Fq 'zone = "example.com"' ${configFile} || {
              echo "FAIL: generated TOML missing zone = \"example.com\"" >&2
              exit 1
            }
            grep -Fq 'credentials_command' ${configFile} || {
              echo "FAIL: generated TOML missing credentials_command" >&2
              exit 1
            }
            grep -Fq 'credentials_env = "CF_API_TOKEN"' ${configFile} || {
              echo "FAIL: generated TOML missing credentials_env = \"CF_API_TOKEN\"" >&2
              exit 1
            }
            grep -Fq 'credentials_file = "/run/credentials/ddns-monitor.service/dynu-example.com.secret"' ${configFile} || {
              echo "FAIL: generated TOML missing provider-scoped credentials_file" >&2
              exit 1
            }
            if grep -Fq 'null' ${configFile}; then
              echo "FAIL: generated TOML contains null" >&2
              exit 1
            fi
            touch "$out"
          '';
      };
    };
}
