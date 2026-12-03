# Distribution build caching measurement

This directory measures how the distribution build (`packages.static`, the
binary inside `vug-<version>-x86_64-linux-musl.tar.gz`) reacts to an
application-only change under three methods:

| method | variant in `variants.nix` | cache kept between A and B |
|---|---|---|
| Builder | `builder`: the former `packages.static` (`buildRustPackage`) with tests | none (`rustPlatform.buildRustPackage`) |
| crane | `crane`: `crane.buildDepsOnly` + `crane.buildPackage` on `pkgsStatic` (as `packages.static`) | the `buildDepsOnly` store path |
| sccache | `sccache`: `builder` with `RUSTC_WRAPPER = "sccache"` | `SCCACHE_DIR` mounted into the sandbox |

Every variant uses the source, `flake.lock` `nixpkgs`, toolchain,
`Cargo.lock`, release profile and features of `packages.static`, and runs
the full test suite, so the test results are comparable.

## Running

```sh
bench/dist-build/run.sh https://github.com/conao3/rust-vug <commit-A> <out-dir> [runs]
bench/dist-build/summarize.py <out-dir>
```

`run.sh` needs a trusted Nix user (it passes `extra-sandbox-paths` for the
sccache directory) and `sudo` for `/var/cache/vug-sccache`. For each run and
method it:

1. clones commit A into an empty directory (no `target/` is carried over),
   and creates commit B by changing only the `vug` CLI doc comment in
   `src/main.rs`;
2. deletes the A and B outputs and the crane dependency output from the Nix
   store and empties the sccache directory;
3. builds A (cold), then B (with the cache A left), recording wall time and
   the build log.

`summarize.py` reports the median and per-run times, the number of
dependency crates `cargo` compiled while building B (`Compiling` lines other
than `vug`), the test totals, the sccache statistics, and the size of what a
CI runner would have to store and transfer: the crane dependency output
(NAR size and `zstd -3` size) and the sccache directory.

## Results

Measured on one 4-vCPU, 15 GB x86_64-linux runner with Nix 2.36.0
(`max-jobs = 1`, `cores = 4`), commit A = `0a8e81b`, 3 runs per method.
Raw times are in `results/times.tsv`; `results/summary.md` is the
`summarize.py` output.

| method | A median | B median | dependency crates rebuilt for B | tests (B) | cache to store and transfer |
|---|---|---|---|---|---|
| Builder | 182 s | 186 s | 297 of 297 | 91 passed, 0 failed | none |
| crane | 227 s | 44 s | 0 | 91 passed, 0 failed | 271 MB NAR (269 MB after `zstd -3`; already zstd) |
| sccache | 199 s | 130 s | 297 `rustc` calls, 296 sccache hits | 91 passed, 0 failed | 300 MB directory (295 MB after `zstd -3`) |

- crane cuts the B build by 76 % against the Builder and compiles no
  dependency crate; its dependency output is an ordinary Nix store path, so
  it is pushed to and substituted from any Nix binary cache keyed by
  `Cargo.lock` and the toolchain, with no sandbox exception.
- sccache cuts B by 30 %: cargo still runs every dependency's build script
  and links each crate, and the cache needs `extra-sandbox-paths` (an impure
  build) plus a separately stored directory larger than crane's.
- crane's A build is 25 % slower than the Builder because it builds the
  dependencies once more as their own derivation; that cost is paid only when
  `Cargo.lock` or the toolchain changes.

**Choice: crane (`buildDepsOnly` + `buildPackage`)**, now used by
`packages.static` and therefore `packages.release`. The measured crane
variant produced a 26.4 MB `vug` against the Builder's 25.8 MB: nixpkgs'
`cargoSetupHook` exports `ZSTD_SYS_USE_PKG_CONFIG=1`, so the Builder links
`pkgsStatic.zstd`, while crane compiled the zstd bundled in `zstd-sys`
(with its legacy decoders). Both `packages.static` and the `crane` variant
now set `ZSTD_SYS_USE_PKG_CONFIG = "1"`; the numbers above were measured
before that and include the bundled zstd in the crane dependency build.
