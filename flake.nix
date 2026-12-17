{
  description = "vug: declarative user environments from signed Nix closures";
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-parts.url = "github:hercules-ci/flake-parts";
    treefmt-nix = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    leanfran = {
      url = "github:conao3/lean-leanfran/420a7dce66dda3cbfd03b884d453cb8de63a0fc6";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane/692f7e9ef2ece8125b466f66f2af532b3edaed0d";
    leankeel = {
      url = "github:conao3/rust-leankeel/a5815bf6a1432902444e14514e26b9421ea0a1f0";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.leanfran.follows = "leanfran";
    };
  };
  outputs =
    inputs:
    inputs.flake-parts.lib.mkFlake { inherit inputs; } {
      systems = [
        "x86_64-linux"
        "aarch64-darwin"
      ];
      imports = [ inputs.treefmt-nix.flakeModule ];
      perSystem =
        { pkgs, system, ... }:
        let
          leanfran = inputs.leanfran.packages.${system}.leanfran;
        in
        {
          treefmt = {
            projectRootFile = "flake.nix";
            programs.nixfmt.enable = true;
            programs.rustfmt.enable = true;
          };
          devShells.default = pkgs.mkShell {
            packages = [
              pkgs.cargo
              pkgs.rustc
              pkgs.clippy
              pkgs.rustfmt
              pkgs.rust-analyzer
              pkgs.lean4
              pkgs.gnumake
              pkgs.bubblewrap
              leanfran
              inputs.leankeel.packages.${system}.default
            ];
            LEANFRAN_CLI = "${leanfran}/bin/leanfran";
          };
          packages.default =
            let
              craneLib = inputs.crane.mkLib pkgs;
              args = {
                pname = "vug";
                version = "0.3.0";
                src = ./.;
                strictDeps = true;
                LEANFRAN_OFFLINE = "1";
                ZSTD_SYS_USE_PKG_CONFIG = "1";
                VUG_BWRAP = "${pkgs.lib.getExe pkgs.bubblewrap}";
                VUG_NIX = "${pkgs.lib.getExe pkgs.nix}";
                VUG_NIX_STORE = "${pkgs.lib.getExe' pkgs.nix "nix-store"}";
                nativeBuildInputs = [
                  pkgs.makeWrapper
                  pkgs.pkg-config
                ];
                buildInputs = [ pkgs.zstd ];
                nativeCheckInputs = [ pkgs.gitMinimal ];
              };
            in
            craneLib.buildPackage (
              args
              // {
                cargoArtifacts = craneLib.buildDepsOnly args;
                postInstall = ''
                  wrapProgram $out/bin/vug \
                    --suffix PATH : ${
                      pkgs.lib.makeBinPath [
                        pkgs.gitMinimal
                        pkgs.openssh
                      ]
                    }
                '';
                meta = {
                  mainProgram = "vug";
                  license = pkgs.lib.licenses.asl20;
                };
              }
            );
          packages.static =
            let
              craneLib = inputs.crane.mkLib pkgs.pkgsStatic;
              args = {
                pname = "vug";
                version = "0.3.0";
                src = ./.;
                strictDeps = true;
                LEANFRAN_OFFLINE = "1";
                ZSTD_SYS_USE_PKG_CONFIG = "1";
                nativeBuildInputs = [ pkgs.pkgsStatic.buildPackages.pkg-config ];
                buildInputs = [ pkgs.pkgsStatic.zstd ];
                VUG_BUNDLED_BWRAP = "1";
                doCheck = false;
              };
            in
            craneLib.buildPackage (
              args
              // {
                cargoArtifacts = craneLib.buildDepsOnly args;
                postInstall = ''
                  install -m 0555 ${pkgs.pkgsStatic.bubblewrap}/bin/bwrap $out/bin/vug-bwrap
                '';
                meta.license = pkgs.lib.licenses.asl20;
              }
            );
          packages.release =
            pkgs.runCommand "vug-release"
              {
                static = inputs.self.packages.${system}.static;
                archive = "vug-${inputs.self.packages.${system}.static.version}-x86_64-linux-musl.tar.gz";
              }
              ''
                mkdir $out
                tar --sort=name --owner=0 --group=0 --numeric-owner --mtime=@0 \
                  -C $static/bin -c vug vug-bwrap | gzip -9n > $out/$archive
              '';
        };
    };
}
