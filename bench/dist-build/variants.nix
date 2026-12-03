# The three distribution-build methods measured by run.sh. Every variant
# builds the same source, nixpkgs, toolchain, Cargo.lock, release profile and
# features as `packages.static`, and runs the test suite.
{
  flake,
  crane,
  sccacheDir ? "/var/cache/vug-sccache",
}:
let
  system = "x86_64-linux";
  pkgs = flake.inputs.nixpkgs.legacyPackages.${system};
  static = flake.packages.${system}.static;
  tested = static.overrideAttrs (old: {
    doCheck = true;
    nativeCheckInputs = (old.nativeCheckInputs or [ ]) ++ [ pkgs.gitMinimal ];
  });
  craneLib = crane.mkLib pkgs.pkgsStatic;
  craneArgs = {
    pname = "vug";
    inherit (static) version;
    src = flake.outPath;
    strictDeps = true;
    LEANFRAN_OFFLINE = "1";
    VUG_BUNDLED_BWRAP = "1";
    nativeBuildInputs = [ pkgs.pkgsStatic.buildPackages.pkg-config ];
    buildInputs = [ pkgs.pkgsStatic.zstd ];
    nativeCheckInputs = [ pkgs.gitMinimal ];
  };
  craneDeps = craneLib.buildDepsOnly craneArgs;
in
{
  builder = tested;
  inherit craneDeps;
  crane = craneLib.buildPackage (
    craneArgs
    // {
      cargoArtifacts = craneDeps;
      postInstall = ''
        install -m 0555 ${pkgs.pkgsStatic.bubblewrap}/bin/bwrap $out/bin/vug-bwrap
      '';
    }
  );
  sccache = tested.overrideAttrs (old: {
    nativeBuildInputs = old.nativeBuildInputs ++ [ pkgs.sccache ];
    RUSTC_WRAPPER = "sccache";
    SCCACHE_DIR = sccacheDir;
    SCCACHE_IDLE_TIMEOUT = "0";
    preBuild = (old.preBuild or "") + ''
      sccache --start-server
      sccache --zero-stats
    '';
    postBuild = (old.postBuild or "") + ''
      echo "sccache stats: build"
      sccache --show-stats
      sccache --zero-stats
    '';
    postCheck = (old.postCheck or "") + ''
      echo "sccache stats: check"
      sccache --show-stats
      sccache --stop-server
    '';
  });
}
