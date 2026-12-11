# Nix flake for vtmux. CI: .github/workflows/nix.yml.
{
  description = "Drop-in tmux 3.8a replacement in Rust on Ghostty's libghostty-vt";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs =
    {
      self,
      nixpkgs,
    }:
    let
      cargoVersion = (lib.importTOML ./Cargo.toml).workspace.package.version;

      # Must match GHOSTTY_VERSION and GHOSTTY_*_SHA256 in
      # third_party/libghostty-rs/libghostty-vt-sys/build.rs.
      ghosttyVersion = "1.1.0";

      vtmux-package =
        {
          lib,
          darwin,
          fetchurl,
          gitMinimal,
          rustPlatform,
          stdenv,
          zig_0_17,
        }:
        let
          ghosttySourceTarball = fetchurl {
            url = "https://release.files.ghostty.org/libghostty-vt/${ghosttyVersion}/libghostty-vt-${ghosttyVersion}.tar.gz";
            sha256 = "e6bc7f1299b57c74c61fbf8d8a05cc102974d0a848731dae568bb7a362eee570";
          };
          ghosttyDepsTarball = fetchurl {
            url = "https://release.files.ghostty.org/libghostty-vt/${ghosttyVersion}/libghostty-vt-${ghosttyVersion}-deps.tar.gz";
            sha256 = "a4165a3ad16193a0740eb77d1b1379d43cfd90f42d42a89bf74ce21794eb5ac8";
          };
        in
        rustPlatform.buildRustPackage {
          pname = "vtmux";
          version = cargoVersion;

          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./LICENSE
              ./README.md
              ./crates
              ./docs/PAPERCUTS.md
              ./third_party
              ./xtask
            ];
          };

          cargoLock = {
            lockFile = ./Cargo.lock;
          };

          strictDeps = true;

          nativeBuildInputs = [
            gitMinimal
            zig_0_17
          ]
          ++ lib.optionals stdenv.hostPlatform.isDarwin [
            darwin.cctools
          ];

          # zig's setup hook overrides configure/build/check/install phases;
          # Cargo drives zig via libghostty-vt-sys's build.rs instead.
          dontUseZigConfigure = true;
          dontUseZigBuild = true;
          dontUseZigCheck = true;
          dontUseZigInstall = true;

          cargoBuildFlags = [
            "--package"
            "vtmux"
          ];

          # Full test suite runs in CI (ci.yml).
          doCheck = false;

          env = {
            GHOSTTY_SOURCE_TARBALL = ghosttySourceTarball;
            GHOSTTY_DEPS_TARBALL = ghosttyDepsTarball;
          };

          postInstall = ''
            test -x $out/bin/vtmux
          '';

          doInstallCheck = true;
          installCheckPhase = ''
            runHook preInstallCheck
            $out/bin/vtmux -V
            runHook postInstallCheck
          '';

          meta = {
            description = "Drop-in tmux 3.8a replacement in Rust on Ghostty's libghostty-vt";
            homepage = "https://github.com/martintrojer/vtmux";
            license = lib.licenses.isc;
            mainProgram = "vtmux";
            platforms = lib.platforms.linux ++ lib.platforms.darwin;
          };
        };

      vtmux-as-tmux-package =
        {
          symlinkJoin,
          vtmux,
        }:
        symlinkJoin {
          name = "vtmux-as-tmux-${vtmux.version}";
          paths = [ vtmux ];
          postBuild = ''
            ln -s vtmux $out/bin/tmux
          '';
          meta = vtmux.meta // {
            mainProgram = "tmux";
          };
        };

      inherit (nixpkgs) lib;
      systems = lib.intersectLists lib.systems.flakeExposed (lib.platforms.linux ++ lib.platforms.darwin);

      forAllSystems = lib.genAttrs systems;
      nixpkgsFor = forAllSystems (system: nixpkgs.legacyPackages.${system});
    in
    {
      checks = forAllSystems (system: {
        inherit (self.packages.${system}) vtmux-debug;
      });

      devShells = forAllSystems (
        system:
        let
          pkgs = nixpkgsFor.${system};
          inherit (self.packages.${system}) vtmux;
        in
        {
          default = pkgs.mkShell {
            packages = [
              pkgs.rustc
              pkgs.cargo
              pkgs.clippy
              pkgs.rustfmt
              pkgs.rust-analyzer
              pkgs.zig_0_17
              pkgs.gitMinimal
            ]
            ++ lib.optionals pkgs.stdenv.hostPlatform.isLinux [
              pkgs.distrobox
            ];

            env = {
              GHOSTTY_SOURCE_TARBALL = vtmux.GHOSTTY_SOURCE_TARBALL;
              GHOSTTY_DEPS_TARBALL = vtmux.GHOSTTY_DEPS_TARBALL;
              RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
            };
          };
        }
      );

      formatter = forAllSystems (system: nixpkgsFor.${system}.nixfmt);

      packages = forAllSystems (
        system:
        let
          pkgs = nixpkgsFor.${system};
          vtmux = pkgs.callPackage vtmux-package { };
          vtmux-as-tmux = pkgs.callPackage vtmux-as-tmux-package { inherit vtmux; };
        in
        {
          inherit vtmux vtmux-as-tmux;

          # Debug build for development and `nix flake check`.
          vtmux-debug = vtmux.overrideAttrs (
            newAttrs: oldAttrs: {
              pname = oldAttrs.pname + "-debug";

              cargoBuildType = "debug";
              cargoCheckType = newAttrs.cargoBuildType;

              dontStrip = true;
            }
          );

          default = vtmux;
        }
      );

      overlays.default = final: _: {
        vtmux = final.callPackage vtmux-package { };
        vtmux-as-tmux = final.callPackage vtmux-as-tmux-package { inherit (final) vtmux; };
      };
    };
}
