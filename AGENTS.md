# vug

> Project status: `vug` is no longer under active development as a Home
> Manager and exception-package replacement. This repository remains public
> as a reference; see `README.md` for details.

`vug` manages declarative user environments from signed Nix closures.
See `docs/home.md` for the environment lifecycle and `docs/record.md` for the
Starlark package registry.

## Lean and Rust

- The deterministic core (version parsing, version ordering, name and version
  syntax, record paths, and the process exit statuses) is defined in Lean
  inside `leanfran::lean!` blocks in the `model` namespace and generated to
  Rust by `leanfran-build`. `src/version.rs` holds the ordering;
  `src/naming.rs` holds the record-name and path rules.
- Rust owns the CLI (`clap`), Starlark evaluation, TOML lock and trust
  parsing, and JSON/text/table output. It does not reimplement ordering or
  the registry name and path rules.
- Lean definitions (`version`):
  - `Component` (`num`/`text`), `RunKind`: parsed component types.
  - `isSeparator`, `digitsToNat`, `runComponent`, `flush`, `parseLoop`,
    `parse`: the version parser.
  - `cmpNat`, `flipOrd`, `compareChars`, `compareList`, `compare`: the
    ordering.
  - `usageStatus` (252), `failureStatus` (254), `otherStatus` (255): process
    exit statuses.
- Lean definitions (`naming`):
  - `isNameFirstChar`, `isNameChar`, `isVersionFirstChar`, `isVersionChar`,
    `nameCharsOk`, `versionCharsOk`: character classes.
  - `starSuffix`, `endsWithStar`: the `.star` suffix test.
  - `validName`, `validVersion`: the registry name and version rules.
  - `shard`, `packageDir`, `versionPath`: the record paths.
- Lean theorems (`version`):
  - `compare_refl`: `compare a a = .eq` for every string.
  - `compare_flip`: `compare b a = flipOrd (compare a b)`.
  - `compare_eq_iff_parse_eq`: `compare a b = .eq ↔ parse a = parse b`.
  - `compare_lt_swap`, `compare_gt_swap`, `compare_eq_swap`: argument
    reversal, derived from `compare_flip`.
  - `compare_lt_trans`: transitivity of the strict order, built on
    `compareList_lt_trans`.
  - Helper lemmas: `cmpNat_eq_iff`, `cmpNat_lt_iff`, `cmpNat_gt_iff`,
    `cmpNat_flip`, `compareChars_eq_iff`, `compareChars_flip`,
    `compareChars_lt_trans`, `compareList_eq_iff`, `compareList_flip`,
    `compareList_lt_trans`.
- Lean theorems (`naming`):
  - `validName_no_slash`, `validVersion_no_slash`: a valid name or version
    contains no `/`.
  - `validName_no_upper`: a valid name contains no uppercase ASCII letter.
  - `validName_nonempty`, `validVersion_nonempty`: a valid name or version
    is not empty.
  - `packageDir_inj`: `packageDir` is injective on valid names.
  - `versionPath_inj`: `versionPath` is injective on valid names and
    versions.
  - `packageDir_no_prefix`: for valid names `a ≠ b`, `packageDir a ++ "/"`
    is not a prefix of `versionPath b v`.
  - Helper lemmas: character-class membership and range facts
    (`isNameChar_toNat`, `isVersionChar_toNat`, `isNameChar_ne_slash`,
    `isVersionChar_ne_slash`, …), `shard_toList`, `shard_length`,
    `packageDir_toList`, `versionPath_toList`, `packageDir_suffix`,
    `prefix_slash_mem`, `suffix_append_cases`, `prefixLen`, and `decide`d
    ground-truth facts (`validName_hello`, `shard_single`, …) for the audit.
- Lean definitions (`merge`, `src/merge.rs`):
  - `ChangeClass`, `Change`: change classification types.
  - `inPackages`, `approvalNeeded`, `classify`: diff classification rules.
  - `CheckStatus`, `Decision`, `decideMerge`: merge decision rules.
  - `pathCovers`, `originMatches`: origin host and port matching, and path
    matching at a `/` boundary.
- Lean theorems (`merge`, `src/merge.rs`):
  - `classify_record_iff`, `classify_nonrecord`, `classify_append_swap`,
    `classify_packages_path`, `classify_plain_repository`.
  - `decideMerge_auto_iff`, `decideMerge_reject_iff`,
    `decideMerge_incomplete_iff`, `decideMerge_append_swap`.
  - `pathCovers_iff`, `originMatches_iff`, `originMatches_append`,
    `originMatches_boundary`.
- Key Rust modules: `src/main.rs` (CLI), `src/environment/` (user
  environments: `cli`, `checked` inputs, `plan`, `manifest`, `ownership`,
  `operation`, `units`, `files`, `credentials`, `login`, `signal`, `fhs`
  sandbox, `abi`, `host`, `tools` for program paths, `lock`, and `record`
  locking), `src/nix_cache*.rs` (NAR verification and owned store),
  `src/provenance.rs`, `src/registry.rs`, `src/evaluate.rs`, `src/merge.rs`,
  `src/observe_os.rs`. `matches_origin` in `src/merge.rs` is the only
  comparison of a source URL with an approved prefix. `bench/dist-build/` holds the distributed build
  benchmark notes and harness.
- `record check-tree --root DIR` uses `src/registry.rs` to evaluate and
  validate registry records, optionally returning their normalized data.

## Generation and verification

- `cargo build` inside `nix develop` (which sets `LEANFRAN_CLI`) regenerates
  `lean/` (the embedded Lean source as a lake package) and
  `.leanfran/cache/` (the generated Rust). Both are committed; `make check`
  verifies they are fresh. The CLI must have the generator version of the
  pinned `leanfran` crates; point `LEANFRAN_CLI` at the CLI of the same release
  when the one in the shell is newer.
- `audit/` is a separate lake package that audits the deterministic functions
  with `#assay` from [leanassay](https://github.com/conao3/lean-leanassay/tree/da091b2d76c449ecb2894de1e7f9650c5a2edb0f). The audit checks whether
  the selected theorems reject the mutations. `make audit` runs Lake with
  `--wfail` and requires zero warnings, holes, untested mutants and timeouts.
  Run `nix develop --command make audit`
  after changing one of these functions or its theorems.
  `Audit/Version.lean` covers `model.compare`.
  `Audit/Naming.lean` covers `model.validName`, `model.validVersion`,
  `model.shard`, `model.packageDir`, and `model.versionPath`.
  It samples arbitrary strings and registry-shaped strings to exercise the
  path theorems' input requirements.
  `Audit/Merge.lean` covers `model.classify`, `model.decideMerge`,
  `model.pathCovers`, and `model.originMatches`. The exit-status constants are outside the audit
  because a theorem about a constant would only repeat its value.
- `nix develop --command make check` runs `nix fmt -- --ci`,
  `cargo clippy --all-targets -- -D warnings`, `lake -d lean build --wfail`,
  leankeel proof hygiene for `lean/LeanRustGen/Embed/vug` using
  `leankeel.toml`, the generated-file freshness check, and `cargo test`.
- Releases run only from `gh workflow run release.yml --ref master -f
  version_bump=patch`: one run bumps `Cargo.toml`, `Cargo.lock`, and both
  versions in `flake.nix`, pushes the commit with the annotated tag
  `v<version>`, publishes the crate to crates.io, and attaches
  `vug-<version>-x86_64-linux-musl.tar.gz`
  (`nix build .#release`) to the GitHub Release. The archive holds the static
  `vug` and `vug-bwrap` (`pkgsStatic.bubblewrap`); the static `vug` is built
  with `VUG_BUNDLED_BWRAP` and runs every sandbox with the `vug-bwrap` next to
  its executable. The `tag` and `publish-crates` jobs wait for the approval of
  the `release` environment. If a later job fails after the tag is pushed,
  rerun the failed job, or dispatch the workflow with
  `-f resume_tag=v<version>` to finish that release without a version bump.
- CI runs `make check`, `make audit`, `nix build`, the release archive check,
  and the `aarch64-darwin` package build with its tests on `macos-latest`.
  Everything under `src/environment/` and `src/observe_os.rs` is Linux only.
- Exit codes: 0 success, 252 usage errors, 254 errors in the input being
  processed (for example an unreadable `file://` path or an invalid record),
  255 anything else. `plan`, `switch`, `home`, `store`, `system`, and
  `record lock` print JSON only and refuse `--output text|table` with 252
  before doing anything; a failure prints its JSON on stdout and its message on
  stderr. `check-tree` prints counts on stdout, and errors on stderr unless the
  output is JSON. `help` works at every command level (`vug help`,
  `vug record help`, `vug record check-tree help`).
