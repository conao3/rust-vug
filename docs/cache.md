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
It requests substitution without local builds and registers generation
GC roots with the daemon. `vug-owned` keeps installed objects under
`${XDG_DATA_HOME:-~/.local/share}/vug/nix-store`, verifies the installed
NARs, and gives the profile access to them at their logical Nix store paths
when running commands. Missing on all origins is reported as
`CACHE_MISSING` (254); an origin that could not be queried does not count
as missing (255).

`vug store doctor --file vug.star` inspects the declared environment.
`vug store gc --profile demo` reports candidates without deleting them;
add `--apply` to remove unreferenced private objects and old generations.
Current, retained, deferred-unit and leased generations keep their roots.
