<p align="center">
  <img src="docs/assets/banner.png" alt="vug: declarative user environments" width="880">
</p>

<p align="center"><strong>Declarative user environments from signed Nix closures</strong></p>

<p align="center">
  <a href="https://github.com/conao3/rust-vug/releases/latest"><img src="https://img.shields.io/github/v/release/conao3/rust-vug" alt="Latest release"></a>
  <a href="https://github.com/conao3/rust-vug/actions/workflows/ci.yml"><img src="https://github.com/conao3/rust-vug/actions/workflows/ci.yml/badge.svg?branch=master" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/conao3/rust-vug" alt="License: Apache-2.0"></a>
  <a href="Cargo.toml"><img src="https://img.shields.io/badge/Rust-edition%202024-orange" alt="Rust edition 2024"></a>
  <a href="lean-toolchain"><img src="https://img.shields.io/badge/Lean-v4.35.0-blue" alt="Lean v4.35.0"></a>
  <a href="https://github.com/conao3/rust-vug/stargazers"><img src="https://img.shields.io/github/stars/conao3/rust-vug?style=flat" alt="GitHub stars"></a>
</p>

<p align="center">
  <a href="#documentation">Documentation</a> |
  <a href="#records">Records</a> |
  <a href="#systems">Systems</a> |
  <a href="#check">Check</a> |
  <a href="https://github.com/conao3/rust-vug/releases">Releases</a> |
  <a href="https://github.com/conao3/vug-packages">vug-packages</a>
</p>

# vug

> [!NOTE]
> **Project status**: `vug` is no longer under active development as a Home Manager and exception-package replacement. This repository remains public as a reference; see [Three Walls I Hit Building vug, a Custom Environment Manager on Nix, in 16 Days](https://s.conao3.com/blog/2026/126d56) for the measured results behind this decision.

vug evaluates `vug.star` without access to the host, then uses a signed
`vug.lock` to retrieve an exact Nix store closure without evaluating or
building packages on the client. A saved plan can change vug-owned dotfiles
and user services, with a persistent journal and retained generations.

```console
$ vug plan
$ vug switch
$ vug home status --profile demo
```

`vug plan` shows what would change without changing anything, and `vug switch`
plans again and applies the result. To apply exactly the plan you reviewed,
save it with `vug home plan > plan.json` and pass it to
`vug home apply --plan plan.json --wait`. These commands require a declaration, signed lock, and per-user trust policy.
See [User environments](docs/home.md) for the setup and current limits.

## Installation

Install from crates.io with `cargo install vug`. For sandboxed commands,
install Bubblewrap so that `bwrap` is on your `PATH`.

User environments run on Linux only. On macOS (`aarch64-darwin`), `vug` offers
`vug version` and the `vug record` checks (`check-tree`, `decide-merge` and
`verify-provenance`); it has no `plan`, `switch`, `home`, `store`, `system` or
`record lock` command there.

The [Linux release archive](https://github.com/conao3/rust-vug/releases)
includes its own `vug-bwrap`. Keep it next to `vug` when unpacking the archive.

## Documentation

| Document | Contents |
|---|---|
| [User environments](docs/home.md) | Starlark declarations, plans, apply, rollback and recovery |
| [Package registry](docs/record.md) | Starlark package and version records |
| [NixOS observation and switching](docs/system.md) | Preview and switch to built NixOS candidates |
| [Merge checks](docs/merge-checks.md) | Merge scope, check results and merge decisions |
| [Caches and roots](docs/cache.md) | Nix signatures, cache policy and garbage collection |
| [Distributed build benchmark](bench/dist-build/README.md) | Benchmark notes and harness for distributed builds |

## Records

```console
$ vug record check-tree --root .
```

The validator reads `packages/<shard>/<name>/package.star` and
`versions/*.star`, and reports invalid records or disallowed module loads.

## Systems

Preview a built NixOS candidate alongside your Home plan:

```sh
vug plan --os-candidate "$(readlink -f ./result)"
```

## Check

```console
$ nix develop --command make check
$ nix develop --command make audit
```

`make check` runs the format check, Clippy, the Lean proof build, leankeel proof
hygiene for `lean/LeanRustGen/Embed/vug` using `leankeel.toml`, the generated-file
consistency check, and the tests. `make audit` runs [leanassay](https://github.com/conao3/lean-leanassay/tree/da091b2d76c449ecb2894de1e7f9650c5a2edb0f) on the theorems and treats audit warnings as errors.
The audit covers 10 functions and 82 mutants, with 78 killed, 3 stillborn,
1 equivalent, zero holes, zero untested mutants and zero timeouts. Run it after changing a
generated function or a theorem. `nix build` produces
`./result/bin/vug`.

## Release

```console
$ gh workflow run release.yml --ref master -f version_bump=patch
```

The release workflow raises the version in `Cargo.toml`, `Cargo.lock`, and
`flake.nix`, pushes that commit and the tag `v<version>`, publishes the crate
to crates.io, and attaches
`vug-<version>-x86_64-linux-musl.tar.gz` (`nix build .#release`) to the
GitHub Release. The archive holds `vug` and `vug-bwrap`; unpack both into the
same directory.

The `tag` and `publish-crates` jobs run in the `release` environment, whose
required reviewers approve each of them. If a run stops after its tag is
pushed, finish that release from the existing tag:

```console
$ gh workflow run release.yml --ref master -f resume_tag=v0.3.1
```

A resumed run builds the tagged commit, skips a crate version that is already
on crates.io, and creates the GitHub Release or replaces its archive.
