# Starlark exception registry

Standard packages resolve directly from the nixpkgs revision pinned in
`vug.star`. The registry supplies exception overlays. Run
`vug record check-tree --root DIR` to validate a public registry. It may have
an empty `packages/` directory or omit it when there are no packages.

```text
lib/*.star
recipes/<file>.nix
packages/<shard>/<name>/package.star
packages/<shard>/<name>/versions/<version>.star
packages/<shard>/<name>/patches/<file>
```

Names and versions follow vug's naming rules. The shard is the first two
characters of the package name, with an underscore after a one-character name.

## Package metadata

```python
PACKAGE = {
    "schema_version": 1,
    "name": "hello",
    "license": "GPL-3.0-or-later",
    "visibility": "public",
    "reason": "fast-lane",
    "recipe": "nix-package",
    "nix_system": "x86_64-linux",
    "nix_attribute": ["hello"],
    "outputs": ["out"],
    "upstream": {
        "homepage": "https://www.gnu.org/software/hello/",
        "sources": ["https://ftp.gnu.org/gnu/hello/"],
    },
}
```

- The name matches the directory and the license is nonempty. Visibility is
  `public` or `private`. The reason is `fast-lane`, `missing`, `patch`,
  `upstream-binary`, or `private`. Private visibility or reason is allowed
  only when locking against a registry declared private.
- The system is `x86_64-linux`. The Nix attribute path has one or more
  nonempty components. Outputs are unique, with at least one name. Output names
  use ASCII letters, digits, underscores, plus signs, and hyphens.
- The recipe is `nix-package` to override an existing derivation, `unpack-elf`
  to unpack and patch ELF files with a single `out` output, or
  `recipes/<file>.nix` for a custom derivation. The custom file must be
  regular, at most 1 MiB, and match `^[a-z0-9][a-z0-9+._-]*\.nix$` with no
  `..`. It receives `{ pkgs, prev, patches, src, version }`. The previous
  attribute value, `prev`, is null when the attribute is absent.
- `upstream.sources` is a nonempty list of unique HTTPS or Git-over-SSH URL
  prefixes. `upstream.homepage` is optional and uses HTTPS.

## Version data

```python
RECORD = {
    "schema_version": 1,
    "version": "2.12.2",
    "nixpkgs_rev": "0123456789abcdef0123456789abcdef01234567",
    "source": {
        "url": "https://ftp.gnu.org/gnu/hello/hello-2.12.2.tar.gz",
        "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    },
}
```

- The version matches the filename stem. `nixpkgs_rev` is a full 40-digit
  lowercase hex commit. The required source URL matches a declared upstream
  prefix at a path boundary, and its SHA-256 is 64 lowercase hex digits. A
  `git+ssh` source also requires a 40-digit lowercase hex `rev`. An HTTPS
  source omits `rev`.
- Optional `dependencies` contains `build` and `run` lists. Each list has
  unique names of other packages present in the registry.
- Optional `patches` lists `{"file": "<filename>", "sha256": "<64 lowercase hex digits>"}`
  entries. Each filename is a single relative component, unique in the record,
  and names a regular file under the package's `patches/` directory whose bytes
  match the digest.

Output names, source prefixes, and dependency lists are sorted in evaluated
records. Starlark records can load modules within their package and shared
modules via `load("//lib/file.star", ...)`. Registry inputs reject symlinks
and cross-package loads. Add `--evaluated` to include normalized records for
the merge checks.
