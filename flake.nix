{
  description = "nixho – NixOS deployment and provisioning tool";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

    crane.url = "github:ipetkov/crane";

    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = {
    self,
    nixpkgs,
    crane,
    rust-overlay,
    ...
  }: let
    supportedSystems = ["x86_64-linux"];
    forAllSystems = f:
      nixpkgs.lib.genAttrs supportedSystems (system:
        f {
          inherit system;
          pkgs = import nixpkgs {
            inherit system;
            overlays = [rust-overlay.overlays.default];
          };
        });
  in {
    packages = forAllSystems ({pkgs, ...}: let
      rustToolchain = pkgs.rust-bin.stable.latest.default;
      craneLib = (crane.mkLib pkgs).overrideToolchain rustToolchain;
      src = craneLib.cleanCargoSource ./.;
      commonArgs = {
        inherit src;
        strictDeps = true;
      };
      cargoArtifacts = craneLib.buildDepsOnly commonArgs;
      app = craneLib.buildPackage (commonArgs
        // {
          inherit cargoArtifacts;
        });
      devRustToolchain = pkgs.rust-bin.stable.latest.default.override {
        extensions = ["rust-src" "rust-analyzer"];
      };
    in {
      default = pkgs.buildEnv {
        name = "nixho-dev";
        paths = [devRustToolchain pkgs.stdenv.cc];
      };
      nixho = app;
    });

    checks = forAllSystems ({
      system,
      pkgs,
    }: let
      rustToolchain = pkgs.rust-bin.stable.latest.default;
      craneLib = (crane.mkLib pkgs).overrideToolchain rustToolchain;
      src = craneLib.cleanCargoSource ./.;
      commonArgs = {
        inherit src;
        strictDeps = true;
      };
      cargoArtifacts = craneLib.buildDepsOnly commonArgs;
    in {
      clippy = craneLib.cargoClippy (commonArgs
        // {
          inherit cargoArtifacts;
          cargoClippyExtraArgs = "--all-targets -- --deny warnings";
        });

      tests = craneLib.cargoTest (commonArgs
        // {
          inherit cargoArtifacts;
        });

      fmt = craneLib.cargoFmt {
        inherit src;
      };

      vm-test = import ./nix/vm-test-resolver.nix {inherit self system;};
      vm-test-ssh = import ./nix/vm-test-ssh.nix {inherit self system;};
      vm-test-rebuild-nixho = import ./nix/vm-test-rebuild-nixho.nix {inherit self system;};
      vm-test-rebuild-reference = import ./nix/vm-test-rebuild-reference.nix {inherit self system;};
      vm-test-rebuild-unmapped = import ./nix/vm-test-rebuild-unmapped.nix {inherit self system;};
      vm-test-rebuild-substituter = import ./nix/vm-test-rebuild-substituter.nix {inherit self system;};
    });

    overlays.default = final: prev: {
      nixho = self.packages.${prev.stdenv.hostPlatform.system}.nixho;
    };

    nixosModules.default = import ./nix/module.nix;

    devShells = forAllSystems ({pkgs, ...}: let
      rustToolchain = pkgs.rust-bin.stable.latest.default.override {
        extensions = ["rust-src" "rust-analyzer"];
      };
    in {
      default = pkgs.mkShell {
        buildInputs = [rustToolchain];
      };
    });
  };
}
