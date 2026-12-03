# Starlark package records

Use `vug record check-tree --root DIR` to validate a registry. Package names
and version names follow vug's existing naming rules. The first two
characters of a package name identify its shard (one character for a
one-character name, followed by an underscore).

```text
lib/*.star
packages/<shard>/<name>/package.star
packages/<shard>/<name>/versions/<version>.star
packages/<shard>/<name>/patches/*.patch
```

A package record exports `PACKAGE`:

```python
PACKAGE = {
    "schema_version": 1,
    "name": "hello",
    "license": "GPL-3.0-or-later",
    "upstream": {"sources": ["https://ftp.gnu.org/gnu/hello/"]},
}
```

A version record exports `RECORD`:

```python
RECORD = {
    "schema_version": 1,
    "version": "2.12.2",
    "build": {
        "kind": "nix-output",
        "nix_system": "x86_64-linux",
        "nixpkgs_rev": "0123456789abcdef0123456789abcdef01234567",
        "nix_attribute": ["hello"],
        "outputs": ["out"],
    },
}
```

An `overlay` record instead identifies a registered overlay and specifies its
visibility, reason and recipe. It may have an immutable source and hashed
patches. `nix-output` records describe an existing Nix output; they have no
source, patch or dependency declarations. Records can load relative modules
within the package and shared modules by `load("//lib/file.star", ...)`.
Symlinks and cross-package loads are rejected. Add `--evaluated` to include
validated, normalized records in the JSON output for merge checks.
