{
  description = "Necessist — find unnecessary code in tests";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";
  inputs.rust-overlay = {
    url = "github:oxalica/rust-overlay";
    inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = import nixpkgs {
            inherit system;
            overlays = [ rust-overlay.overlays.default ];
          };
          toolchain = pkgs.rust-bin.stable.latest.minimal;
          rustPlatform = pkgs.makeRustPlatform {
            cargo = toolchain;
            rustc = toolchain;
          };
          manifest = builtins.fromTOML (builtins.readFile ./necessist/Cargo.toml);
          workspace = builtins.fromTOML (builtins.readFile ./Cargo.toml);
          workspacePackage = workspace.workspace.package;
          name = manifest.package.name;
        in
        {
          necessist = rustPlatform.buildRustPackage {
            pname = name;
            version = workspacePackage.version;
            src = pkgs.nix-gitignore.gitignoreFilterSourcePure pkgs.lib.cleanSourceFilter [
              ./.gitignore
            ] ./.;

            cargoLock.lockFile = ./Cargo.lock;
            cargoBuildFlags = [
              "--package"
              name
            ];

            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = [
              pkgs.libgit2
              pkgs.openssl
              pkgs.sqlite
            ];

            # Integration tests require network access and external test frameworks.
            doCheck = false;
            doInstallCheck = true;
            installCheckPhase = ''
              runHook preInstallCheck
              "$out/bin/${name}" --version
              runHook postInstallCheck
            '';

            meta = {
              description = manifest.package.description;
              homepage = workspacePackage.repository;
              license =
                if workspacePackage.license == "AGPL-3.0" then
                  pkgs.lib.licenses.agpl3Only
                else
                  pkgs.lib.meta.getLicenseFromSpdxId workspacePackage.license;
              mainProgram = name;
              platforms = systems;
            };
          };
          default = self.packages.${system}.necessist;
        }
      );
      checks = forAllSystems (system: {
        inherit (self.packages.${system}) necessist;
      });
    };
}
