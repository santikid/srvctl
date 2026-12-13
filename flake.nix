{
  description = "Keeps Docker Compose projects on a host in step with a Git repository";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/9166c1c574e359658c018c4a8a852ded7e553a18";
  outputs = {
    self,
    nixpkgs,
    ...
  }: let
    eachSystem = nixpkgs.lib.genAttrs ["x86_64-linux" "aarch64-linux" "aarch64-darwin"];
  in {
    nixosModules.default = import ./nix/module.nix {inherit self;};
    checks = nixpkgs.lib.genAttrs ["x86_64-linux" "aarch64-linux"] (system: {
      module = import ./nix/check.nix {inherit self nixpkgs system;};
    });
    packages = eachSystem (system: let
      pkgs = nixpkgs.legacyPackages.${system};
    in {
      default = pkgs.rustPlatform.buildRustPackage {
        pname = "srvctl";
        version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;
        src = ./.;
        cargoLock.lockFile = ./Cargo.lock;
        # The tests use real Git and render projects with the real Compose.
        nativeCheckInputs = [pkgs.git pkgs.docker-compose];
        meta.mainProgram = "srvctl";
      };
    });
    devShells = eachSystem (system: let
      pkgs = nixpkgs.legacyPackages.${system};
    in {
      validation = pkgs.mkShell {
        packages = with pkgs; [
          bash
          git
          gnused
          gnutar
          gitleaks
          jq
          yq-go
          nginx
          docker-compose
          shellcheck
          self.packages.${system}.default
          (writeShellScriptBin "srvctl-validate" (builtins.readFile ./nix/validate.sh))
        ];
        NGINX_MIME_TYPES = "${pkgs.nginx}/conf/mime.types";
      };
      default = pkgs.mkShell {
        packages = with pkgs; [rustc cargo rustfmt clippy git gitleaks docker-compose];
      };
    });
  };
}
