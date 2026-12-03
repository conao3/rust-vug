# User environments

On Linux, a `vug.star` file describes a profile for one host, user, system
and store backend. `configure(ctx)` returns the declaration. Evaluation has
no filesystem, network, subprocess, clock or environment primitives.
`load()` can read relative `.star` modules under the declaration root.
Evaluation is bounded in a separate process.

```python
def configure(ctx):
    return {
        "schema_version": 1,
        "profile": {
            "id": "demo",
            "kind": "home",
            "host": "example-host",
            "user": "example-user",
            "system": "x86_64-linux",
            "store_backend": "nix-daemon",
        },
        "nixpkgs": {
            "rev": "0123456789abcdef0123456789abcdef01234567",
            "allow_unfree": False,
            "permitted_insecure": [],
        },
        "packages": {"hello": {"attr": ["hello"], "outputs": ["out"]}},
        "dotfiles": {".config/demo.conf": {"owner": "vug", "source": "demo.conf"}},
    }
```

Supply a signed `vug.lock` alongside the declaration and configure
[`trust.toml`](cache.md). The lock binds the normalized declaration,
Nixpkgs revision and flags, resolved attributes, fixed runtime tools and
the complete closure. The declaration digest is independent of the location
of the copied source files; the declared host remains part of the digest.
Planning and applying check that the declaration matches the local host.

| Command | Effect |
|---|---|
| `vug home plan > plan.json` | Observe owned files and affected units; save a read-only plan. |
| `vug home apply --plan plan.json [--wait]` | Recheck under the operation lock, acquire and pin the closure, then apply. |
| `vug home status --operation UUID` | Inspect the operation, outcome and recovery status. |
| `vug home status --profile demo` | Inspect the active generation and pending operations. |
| `vug home rollback --generation 1 > rollback.json` | Plan a return to a retained generation. Apply this plan separately. |
| `vug home recover --operation UUID [--wait]` | Retry guarded restoration after an interrupted or uncertain operation. |
| `vug home dev -- PROGRAM ARGS` | Run with the active generation on PATH and lease it. |
| `vug home run --command NAME -- ARGS` | Run a named command from the active declaration. |

Apply and recovery require a working systemd user manager, `Linger=yes`,
and a vug executable installed at an immutable Nix store path. The worker
is started as a transient user service, not as an SSH child process. Its
status and journal live under `${XDG_STATE_HOME:-~/.local/state}/vug`.
Neither an unowned path with a `.backup` sibling nor a path with another
owner is replaced. Managed user units do not override units from another
owner. `tmux-server.service` is protected even when not named in trust
configuration. After an uncertain unit job, inspect the operation and the
user manager before attempting recovery.

The client consumes signed locks; it does not generate them. Command-scoped
FHS is not enabled. Credentialed units are rejected; `next-login` changes
are held but not automatically promoted at login.
