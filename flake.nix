{
  description = "Mount llms.txt documentation sites as a read-only filesystem";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs = {nixpkgs, ...}: let
    systems = [
      "x86_64-linux"
      "aarch64-linux"
      "x86_64-darwin"
      "aarch64-darwin"
    ];
    forAllSystems = nixpkgs.lib.genAttrs systems;
  in {
    packages = forAllSystems (system: let
      pkgs = import nixpkgs {inherit system;};
    in {
      default = pkgs.rustPlatform.buildRustPackage {
        pname = "docfs";
        version = "0.1.0";
        src = ./.;

        cargoLock.lockFile = ./Cargo.lock;

        nativeBuildInputs = [pkgs.pkg-config];
        buildInputs = pkgs.lib.optionals pkgs.stdenv.isDarwin [pkgs.libiconv];

        meta = {
          description = "Mount llms.txt documentation sites as a read-only filesystem";
          homepage = "https://github.com/rgodha24/docfs";
          license = pkgs.lib.licenses.mit;
          mainProgram = "docfs";
          platforms = systems;
        };
      };
    });
  };
}
