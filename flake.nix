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
      url = "github:conao3/lean-leanfran";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane";
    leankeel = {
      url = "github:conao3/rust-leankeel";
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
          version = "0.3.1";
          leanfran = inputs.leanfran.packages.${system}.leanfran;
          isLinux = pkgs.stdenv.hostPlatform.isLinux;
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
              leanfran
              inputs.leankeel.packages.${system}.default
            ]
            ++ pkgs.lib.optionals isLinux [ pkgs.bubblewrap ];
            LEANFRAN_CLI = "${leanfran}/bin/leanfran";
          };
          packages = {
            default =
              let
                craneLib = inputs.crane.mkLib pkgs;
                args = {
                  pname = "vug";
                  inherit version;
                  src = ./.;
                  strictDeps = true;
                  LEANFRAN_OFFLINE = "1";
                  ZSTD_SYS_USE_PKG_CONFIG = "1";
                  VUG_NIX = "${pkgs.lib.getExe pkgs.nix}";
                  VUG_NIX_STORE = "${pkgs.lib.getExe' pkgs.nix "nix-store"}";
                  nativeBuildInputs = [
                    pkgs.makeWrapper
                    pkgs.pkg-config
                  ];
                  buildInputs = [ pkgs.zstd ];
                  nativeCheckInputs = [ pkgs.gitMinimal ];
                }
                // pkgs.lib.optionalAttrs isLinux {
                  VUG_BWRAP = "${pkgs.lib.getExe pkgs.bubblewrap}";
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
          }
          // pkgs.lib.optionalAttrs (system == "x86_64-linux") {
            static =
              let
                craneLib = inputs.crane.mkLib pkgs.pkgsStatic;
                args = {
                  pname = "vug";
                  inherit version;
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
            release =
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
    };
}
