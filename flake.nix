{
  description = "Flake for nmxstamusctl";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, flake-utils }:
    let
      perSystem = flake-utils.lib.eachDefaultSystem (system:
        let
          pkgs = import nixpkgs {
            inherit system;
          };

          version = builtins.replaceStrings [ "\n" ] [ "" ] (builtins.readFile ./VERSION);
          gitCommit = self.shortRev or "dirty";

          nmxstamusctl = pkgs.buildGoModule {
            pname = "nmxstamusctl";
            inherit version;

            src = ./.;

            vendorHash = "sha256-hpP/zALnfB0x8qkdcbDcoHuqXQgHcksWFcdUC9SgmLk=";

            subPackages = "cmd";
            env.CGO_ENABLED = 0;

            nativeBuildInputs = [ pkgs.installShellFiles ];

            ldflags = [
              "-X stamus-ctl/internal/app.Arch=${system}"
              "-X stamus-ctl/internal/app.Commit=${gitCommit}"
              "-X stamus-ctl/internal/app.Version=${version}"
              "-X stamus-ctl/internal/logging.envType=prd"
              "-extldflags=-static"
            ];

            postInstall = ''
              mv $out/bin/cmd $out/bin/nmxstamusctl

              # Install shell completions
              installShellCompletion --cmd nmxstamusctl \
                --bash <($out/bin/nmxstamusctl completion bash) \
                --fish <($out/bin/nmxstamusctl completion fish) \
                --zsh <($out/bin/nmxstamusctl completion zsh)
            '';

            meta = with pkgs.lib; {
              description = "CLI for managing Stamus Security Platform";
              homepage = "https://github.com/SemBi0s/netmetrix_stamusctl";
              license = licenses.mit;
            };
          };
        in
        {
          packages.default = nmxstamusctl;
          apps.default = flake-utils.lib.mkApp {
            drv = nmxstamusctl;
          };
          devShells.default = pkgs.mkShell {
            packages = with pkgs; [ go golangci-lint gotools gofumpt air go-swag hadolint trivy ];
          };
        }
      );

      # NixOS VM integration tests (Linux only)
      linuxChecks = let
        system = "x86_64-linux";
        pkgs = import nixpkgs { inherit system; };
      in {
        checks.${system} = {
          nixos-test = pkgs.testers.runNixOSTest (
            import ./tests/nixos/vm-test.nix {
              inherit pkgs;
              nmxstamusctl = perSystem.packages.${system}.default;
            }
          );

          iso-test = pkgs.testers.runNixOSTest (
            import ./tests/nixos/iso-test.nix {
              inherit pkgs;
              nmxstamusctl = perSystem.packages.${system}.default;
            }
          );
        };

        packages.${system}.iso = import ./nix/iso.nix {
          inherit nixpkgs;
          nmxstamusctl = perSystem.packages.${system}.default;
        };
      };
    in
    nixpkgs.lib.recursiveUpdate perSystem linuxChecks;
}
