{
  description = "Corona";

  nixConfig = {
    extra-substituters = [
      "https://projects.cache.profidev.io"
    ];

    extra-trusted-public-keys = [
      "profidev.cachix.org:tg4xEn64UMdvA5jJYT8omo/CQHk8+spLyeGT2YAku70="
    ];
  };

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    # only for the greeter VM: Umbriel's login mode is not in nixpkgs yet
    pollen = {
      url = "github:noctalia-dev/pollen/fe7a193263cbf1936f80a5bbdb634c176828195b";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
      ...
    }:
    (flake-utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = nixpkgs.legacyPackages.${system};

        pkg = pkgs.callPackage ./nix/package.nix { };
      in
      {
        packages = {
          default = pkg;
          corona = pkg;
          # PR build check: no fat LTO and no optimization, it only proves the package builds
          ci = pkg.overrideAttrs (old: {
            env = (old.env or { }) // {
              CARGO_PROFILE_RELEASE_LTO = "off";
              CARGO_PROFILE_RELEASE_CODEGEN_UNITS = "16";
              CARGO_PROFILE_RELEASE_OPT_LEVEL = "0";
            };
          });
        };
      }
    ))
    // {
      overlays.default = final: _: {
        corona = final.callPackage ./nix/package.nix { };
      };

      nixosModules.default = import ./nix/nixos-module.nix self;
      homeModules.default = import ./nix/home-module.nix self;
      nixosModules.greeter = import ./nix/greeter-module.nix self;

      checks.x86_64-linux.greeter-module = import ./nix/greeter-check.nix {
        inherit self;
        pkgs = nixpkgs.legacyPackages.x86_64-linux;
        inherit (nixpkgs) lib;
      };

      nixosConfigurations.greeter-vm = nixpkgs.lib.nixosSystem {
        system = "x86_64-linux";
        specialArgs.umbriel = self.inputs.pollen.packages.x86_64-linux.umbriel;
        modules = [
          self.nixosModules.greeter
          ./nix/greeter-vm.nix
        ];
      };
    };
}
