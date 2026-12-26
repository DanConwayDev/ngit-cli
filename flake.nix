{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    # Unstable no longer supports Intel macOS; retain its supported stable branch.
    nixpkgs-intel-darwin.url = "github:NixOS/nixpkgs/nixpkgs-26.05-darwin";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane";

    # Suspended. The fixture was disabled for a25396d8 under libgit2 1.9 and
    # has not been re-tested since; Buzz has moved on from this pin.
    # Review and pin a current buzz.nix revision before restoring the fixture.
    # Re-enable this input, add `buzz` to the outputs arguments and restore
    # the packages and shell hook below. See docs/explanations/buzz-support.md.
    # buzz = {
    #   url = "github:mulatta/buzz.nix/fc51e7947203fc8974fcea71cdea148a59d6d0e7";
    # };
  };

  outputs = { self, nixpkgs, nixpkgs-intel-darwin, rust-overlay, crane, ... }:
    let
      forAllSystems = nixpkgs.lib.genAttrs [
        "aarch64-linux" "x86_64-linux" "aarch64-darwin" "x86_64-darwin"
      ];
      perSystem = forAllSystems (system:
      let
        overlays = [ (import rust-overlay) ];
        packageSet = if system == "x86_64-darwin" then nixpkgs-intel-darwin else nixpkgs;
        pkgs = import packageSet { inherit system overlays; };
        # git2 0.22 requires libgit2 2.0.x. Keep the override local to
        # ngit until both nixpkgs pins supply a compatible version.
        ngitLibgit2 = pkgs.libgit2.overrideAttrs {
          version = "2.0.0";
          src = pkgs.fetchFromGitHub {
            owner = "libgit2";
            repo = "libgit2";
            tag = "v2.0.0";
            hash = "sha256-LnQBAxITKT6aJsRVVaO1e1MOrKoTuOkFcl605bcCWoc=";
          };
        };
        ci = import ./.ngit/nix/workflows {
          inherit pkgs ngitLibgit2;
          src = self;
          craneLib = (crane.mkLib pkgs).overrideToolchain pkgs.rust-bin.stable.latest.default;
          ngit-grasp = ngit-grasp-pkg;
          ngit-package = self.packages.${system}.default;
        };
        manifest = pkgs.lib.importTOML ./Cargo.toml;
        # Pin the 3.2.0 release-preparation commit on the fixture mirror.
        ngitGraspRevision = "004849fe76e83488542d284bbea7911dc63a4e41";
        ngitGraspSource = pkgs.fetchgit {
          url = "https://gitnostr.com/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/ngit-grasp.git";
          rev = ngitGraspRevision;
          hash = "sha256-NYUyqiCKmtpsaX9H9XOZ2OEh89nk1Yt3z4iOnI+NjCA=";
          fetchSubmodules = false;
        };
        ngit-grasp-pkg = pkgs.rustPlatform.buildRustPackage {
          pname = "ngit-grasp";
          version = "3.2.0";
          src = ngitGraspSource;
          NGIT_BUILD_REVISION = ngitGraspRevision;
          cargoLock.lockFile = "${ngitGraspSource}/Cargo.lock";
          cargoBuildFlags = [ "-p" "ngit-grasp" ];
          nativeBuildInputs = with pkgs; [ pkg-config git ];
          buildInputs = with pkgs; [ openssl ];
          # The upstream library tests require Git and other ambient state that
          # is unavailable in the build sandbox. The ngit integration suite
          # exercises the resulting binary instead.
          doCheck = false;
        };
        # Restore with the Buzz CI steps once the fixture is revalidated.
        # buzz-test-packages = pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
        #   buzz.packages.${system}.buzz-server-binaries
        #   pkgs.postgresql_17
        #   pkgs.redis
        #   pkgs.garage_2
        # ];
      in with pkgs; {
        devShells.default = mkShell {

          nativeBuildInputs = [
            # override rustfmt with nightly toolchain version to support unstable features
            # ideally this wouldn't be pinned to a specific nightly version but
            # selectLatestNightlyWith isn't support with mixed toolchains
            # https://github.com/oxalica/rust-overlay/issues/136
            (lib.hiPrio rust-bin.nightly."2026-08-27".rustfmt)
            # (rust-bin.stable.latest.override { extensions = [ "rust-analyzer" ]; })
            rust-bin.stable.latest.default
          ];

          buildInputs = [
            pkg-config # required by git2
            ngitLibgit2 # Nix builds disable implicit vendoring
            gitlint
            openssl
            dbus
            ngit-grasp-pkg
          ]; # Restore `++ buzz-test-packages` with the Buzz fixture.
          shellHook = ''
            # auto-install git hooks
            dot_git="$(git rev-parse --git-common-dir)"
            if [[ ! -d "$dot_git/hooks" ]]; then mkdir "$dot_git/hooks"; fi
            for hook in git_hooks/* ; do ln -sf "$(pwd)/$hook" "$dot_git/hooks/" ; done

            # For rust-analyzer 'hover' tooltips to work.
            export RUST_SRC_PATH=${pkgs.rustPlatform.rustLibSrc}

            # Point the test harness at the exact pinned ngit-grasp binary.
            export NGIT_GRASP_BIN=${ngit-grasp-pkg}/bin/ngit-grasp

          '';
          # When the Buzz fixture is restored, append this to shellHook:
          # + lib.optionalString stdenv.hostPlatform.isLinux ''
          #   export BUZZ_RELAY_BIN=${buzz.packages.${system}.buzz-server-binaries}/bin/buzz-relay
          # ''
        };
        ciCommands = ci.commands // {
          archives = import ./.ngit/nix/workflows/archives.nix {
            inherit pkgs;
            src = self;
            craneLib = (crane.mkLib pkgs).overrideToolchain pkgs.rust-bin.stable.latest.default;
          };
        };
        packages.ci-dependencies = ci.dependencies;
        packages.ci-test-server = ci.test-server;
        # Create packages for each binary defined in Cargo.toml
        packages.default = pkgs.rustPlatform.buildRustPackage {
          pname = manifest.package.name;
          version = manifest.package.version;
          src = ./.;
          cargoLock.lockFile = ./Cargo.lock;
          buildInputs = [
            pkg-config # required by git2
            ngitLibgit2 # Nix builds disable implicit vendoring
            openssl
            dbus
          ];
          nativeBuildInputs = [
            pkg-config # required by git2
            openssl
            dbus
          ];
          doCheck = false;
        };
        # Create a tarball for the built package
        packages.tarball = stdenv.mkDerivation {
          name =
            "${manifest.package.name}-${manifest.package.version}-${system}.tar.gz";
          buildInputs = [ coreutils ];
          buildPhase = ''
            tar -czf $out/${manifest.package.name}-${manifest.package.version}-${system}.tar.gz -C $out .
          '';
        };
      });
    in {
      packages = forAllSystems (system: perSystem.${system}.packages);
      devShells = forAllSystems (system: perSystem.${system}.devShells);
      ngit-ci.commands = forAllSystems (system: perSystem.${system}.ciCommands);
    };
}
