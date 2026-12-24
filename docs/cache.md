# Nix caches and roots

The signed lock supplies the exact NAR hashes, sizes, references and
signatures. The client validates the lock against a UID-owned trust file at
`${XDG_CONFIG_HOME:-~/.config}/vug/trust.toml`. For example:

```toml
schema_version = 1
protected_units = ["tmux-server.service"]
reserved_paths = [".config/externally-managed"]

[lock_keys]
demo = "<base64 Ed25519 public key>"

[substituters."https://cache.nixos.org"]
profiles = ["demo"]

[substituters."https://cache.nixos.org".keys]
"cache.nixos.org-1" = "6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY="
```

The policy restricts each allowed HTTPS origin to listed profiles. The
official Nix cache must use the official public key. The client does not
follow cache redirects. A private origin is only allowed with the
`vug-owned` backend, never through the shared daemon.

`nix-daemon` uses the local daemon and its existing trust restrictions.
It registers generation GC roots with the daemon and ordinarily obtains
missing objects by substitution. `vug-owned` keeps installed objects under
`${XDG_DATA_HOME:-~/.local/share}/vug/nix-store`, verifies the installed
NARs, and gives the profile access to them at their logical Nix store paths
when running commands. Missing on all origins is reported as
`CACHE_MISSING` (254); an origin that could not be queried does not count
as missing (255). An origin that serves corrupt or invalid data is skipped for
the next permitted one, and its error (254) is reported when no origin serves
the object intact.

An object in the private store that vug installed and that no longer matches
its locked NAR hash is fetched again from the permitted origins and replaced
atomically, both when a closure is acquired and before `vug home run` or
`vug home dev` starts a program. A mismatching object without vug's ownership
marker is an error and stays as it is.

`vug store doctor --file vug.star` inspects the declared environment.
`vug store gc --profile demo [--keep N]` (default `2`, minimum `1`) reports
candidates without deleting them; add `--apply` to remove unreferenced private
objects, old generations and old operation records. `--keep` also sets how many
finished operations of the profile stay under `operations/`. Operations that
are running, need recovery, or made the current generation active always stay.
The report lists them as `removed_generations`, `removed_operations` and
`removed_paths`.
Current, retained, deferred-unit and leased generations keep their roots.

## Planned local builds

`vug record lock --allow-local-build` permits a locally realised package
derivation when an output or a reachable reference is absent from all
permitted caches. Package attributes include `drv_path` when Nix provides
one. Locally sourced entries get their exact NAR hash, size and references
from the daemon and are marked `local_build = true`. The lock signature
covers these entries, including any entries without cache signatures.
With the flag omitted, lock generation requires cache signatures for
every entry.

`vug plan` records an acquisition by store path under `fixed.acquisition`.
The plan ID binds these decisions.

| Acquisition | Meaning |
|---|---|
| `local_present` | The object is in the selected store. Planning skips cache probes for it. |
| `substitute` | A permitted cache reports matching signed metadata. |
| `local_build` | The daemon can realise a locked derivation that covers the path. Cache metadata was absent or the lock marked the path for local build. |
| `blocked` | The path has a per-path reason such as `cache_missing` or `unavailable_unknown`. Apply rejects blocked plans. |

Apply verifies the realised store paths against the lock. Substitution
disables build jobs. A disappeared planned substitute produces
`CACHE_MISSING` and requires a new plan. For a planned build, apply first
tries substitution from permitted caches. If that succeeds, the operation
lists the path in `avoided_local_builds`. Otherwise apply asks the daemon
to realise the locked derivation. The daemon must have access to the
derivation and its build inputs. The private store only accepts local
objects and substitutions.
