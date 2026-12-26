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

For daily use, run `vug plan` to see what would change and `vug switch` to
apply it. The `vug home` commands work on Home alone, with saved plans,
rollback and recovery.

| Command | Effect |
|---|---|
| `vug home verify [--file FILE] [--lock LOCK]` | Verify the declaration, its signed lock, and local inputs without planning or applying. |
| `vug home plan [--file FILE] [--lock LOCK] [--allow-protected UNIT] > plan.json` | Observe owned files and affected units and save a read-only Home plan. |
| `vug plan [--file FILE] [--lock LOCK] [--allow-protected UNIT] [--os-candidate STORE_PATH] > plan.json` | Produce a read-only Home plan with an observation of any [OS change](system.md). |
| `vug switch [--file FILE] [--lock LOCK] [--allow-protected UNIT] [--os-candidate STORE_PATH] [--dry-run]` | Plan Home, switch to a changed NixOS candidate if supplied, then apply Home and report both outcomes. |
| `vug home apply --plan plan.json [--wait]` | Recheck under the operation lock, acquire and pin the closure, then apply. |
| `vug home status --operation UUID` | Inspect the operation, outcome and recovery status. |
| `vug home status --profile demo` | Inspect the active generation, pending operations, and deferred units. |
| `vug home rollback [--file FILE] [--lock LOCK] [--allow-protected UNIT] --generation 1 > rollback.json` | Plan a return to a retained generation. Apply this plan separately. |
| `vug home recover --operation UUID [--wait]` | Retry guarded restoration after an interrupted or uncertain operation. |
| `vug home dev [--file FILE] -- PROGRAM ARGS` | Run with the active generation on PATH and lease it. |
| `vug home run [--file FILE] --command NAME -- ARGS` | Run a named command from the active declaration. |

These commands, `vug store`, `vug system` and `vug record lock` report JSON
only; `--output text` or `--output table` is a usage error (252) and has no
effect on the host. A failure prints a JSON object with `code` and `detail` on
stdout and its message on stderr. `home run` and `home dev` pass the program's
own output through.

`home verify` checks that the declaration targets the local host, the lock
matches that declaration, and the signature and closure metadata satisfy
`trust.toml`. It also checks that the referenced local inputs can be read and
managed files can be rendered. It prints the declaration and lock digests,
the lock key name, and counts for packages, runtime tools, and closure paths
(including paths marked for local builds). It does not contact a cache or
systemd, access the Nix store, check for Home ownership conflicts, or create
state. Use `home plan` to check whether the changes can be applied.

Apply and recovery require a working systemd user manager, `Linger=yes`,
and an immutable vug executable: a Nix store path, or (for the static
release on a host without Nix) a regular file owned by root or the user whose
file and ancestor directories are not writable by group, others, or another
user. The worker
is started as a transient user service, not as an SSH child process. Its
status and journal live under `${XDG_STATE_HOME:-~/.local/state}/vug`.
User units are linked into `${XDG_CONFIG_HOME:-~/.config}/systemd/user`, which
must be on the user manager's unit path, so set `XDG_CONFIG_HOME` for the
manager as well when you change it. vug runs `systemctl`, `systemd-run`,
`loginctl`, `sudo`, `nix`, `nix-store` and `bwrap` by absolute path: the one
fixed when the package was built, else the first executable in an absolute
`PATH` entry. On NixOS, `sudo` is `/run/wrappers/bin/sudo`.
The private store under `${XDG_DATA_HOME:-~/.local/share}/vug/nix-store`
is bound to the state directory on first use. Use a separate data directory
when selecting a different state directory; GC refuses to prune a store
whose state directory it cannot verify.
Neither an unowned path with a `.backup` sibling nor a path with another
owner is replaced. Managed user units do not override units from another
owner; a path counts as Home Manager's when it, or a file or link above it,
is placed by the profile's generation or one named by the
`home-manager-<user>.service` unit or its drop-ins. `tmux-server.service` is
protected even when not named in trust configuration. A planned unit may not
reach a protected unit through any chain of `PartOf`, `BindsTo`, `Requires`,
`Wants`, `Conflicts`, trigger or propagation links, active or not (targets
and slices are checked but not followed; cycles end the walk); the chain is
recorded in the plan's preconditions and walked again just before the job.
A failed apply restores the previous files and units, and removes the parent
directories it created that are empty. After an uncertain unit job, inspect the operation and the
user manager before attempting recovery.

## Managed files and desktop

Each `dotfiles` entry requires `owner = "vug"` and one of these forms.

- `source = "relative/path"` copies a regular file from below the declaration directory.
- `format = "json"`, `"toml"`, `"yaml"`, or `"ini"` serializes `data` in key order. TOML requires a table and forbids nulls. INI accepts top-level scalars and sections of scalars. INI keys and sections cannot contain control characters or delimiters, and values must fit on one line. An INI null renders as an empty value. YAML uses YAML 1.2 flow syntax.
- `text = "..."` writes literal UTF-8 up to 16 MiB. NUL bytes are rejected.

These files are staged in the generation with mode 0644 for literal text
or 0444 for other dotfiles. Vug links them into Home with the same
ownership, backup and rollback checks.

A managed file edited in place no longer matches its recorded content.
`home status --profile` lists it under `edited_files`, and a plan fails with
`OWNERSHIP_CONFLICT` naming that file while the link to it remains. Other files
are unaffected. To keep the edit, declare the same content; to give it up,
remove the link in Home and plan again. A generation with an edited file is not
a rollback target.

Every generation
has a `bin` directory with links to executable files in the selected
package outputs. Two outputs providing different targets for the same
program name cause the operation to fail.

Home activation points the state directory's `current` link at
`profiles/<id>/current`. An entry in `desktop_entries` requires
`owner = "vug"`, `name`, `package` and `executable`. Specify `executable`
as a basename or as `bin/<app>` in the named package's `output` (default
`out`). Optional fields are `args`, `icon`, `comment`, `categories`,
`terminal` and `no_display`. Vug manages
`.local/share/applications/<id>.desktop` as a mode 0644 generation file. Its
`Exec` uses the absolute state path `current/bin/<app>` and literal
arguments. Desktop launch requires the executable's Nix store paths to be
visible to the desktop session. In desktop values, backslashes are escaped as
`\\` and only leading and trailing spaces as `\s`.

A declaration can include up to 128 single-line `warnings`. Each
warning is limited to 4096 bytes. Plan and switch output includes them.

## User units

Each `timers` key is a `vug-<id>.timer`. Set `owner = "vug"`, name a
declared service in `unit`, and supply at least one of `on_calendar`,
`on_boot_sec`, or `on_unit_active_sec`. `persistent` defaults to false
and `enabled` defaults to true. Enabled timers are linked into
`timers.target.wants`. After daemon reload, vug issues jobs per timer as
its managed definition or enabled state changes. Timer and service links
have the same ownership and protection checks.

A service with `restart_policy = "reload"` requires either
`reload_executable` with optional `reload_args`, or `reload_signal`
(`HUP`, `USR1`, or `USR2`). Vug reloads active services with this policy
when their definition or a managed dotfile changes and waits for the
systemd reload job.
For signal reloads, the locked vug executable runs
`vug internal signal --signal SIGNAL --unit UNIT --pid "${MAINPID}"`, which
sends the signal to systemd's main PID after checking that the process is in
the unit's control group. The `runtime.vug` in the lock must support `--unit`.
Completion of the job confirms signal delivery.

For a unit with `restart_policy = "next-login"`, the active definition stays
in place until a new login for the profile UID. The generated user service
listens to logind, ignores sessions already present when the change was
queued, and makes and rechecks a fresh plan from the saved inputs. If those
inputs have changed, run `home plan` and apply it again. When the
deferred apply fails, the service exits with the exit code of that apply, so
`systemctl --user status` shows the failure, and systemd starts it again for
the next login. A protected unit is
never activated by the login service. Linger alone is not a login.

For unit credentials, list declaration secret IDs in the unit's
`credentials` array. Each secret names an encrypted YAML input relative
to the declaration and a `key` path into the document; the selected value must be a string.
Quote numbers and booleans in the YAML file. Include SOPS as a
fixed `runtime.sops` in the signed lock, and set `sops_age_key_file` in
`trust.toml` to an absolute path to a private, UID-owned age key file.
Vug retains the encrypted inputs with the generation, checks decryption
before switching, and starts a oneshot service to deliver the selected
values via systemd `LoadCredential` from the private runtime directory.

The client consumes signed locks; it does not generate them. Management CI
writes the lock with `vug record lock [--file vug.star] [--lock vug.lock]
--signing-key KEY --runtime vug=STORE_PATH:bin/vug[=DRV_PATH] [--trust trust.toml]
[--allow-local-build]
[--host HOST --user USER]`. It evaluates the declaration, resolves each
package output with `nix eval` against the pinned nixpkgs revision and
configuration (import-from-derivation disabled, nothing built), and fetches
the closure's narinfo from the substituters `trust.toml` permits for the
profile. Every closure entry must be reachable from the outputs and fixed runtimes.
Cache entries must have a trusted NAR signature. See [planned local builds](cache.md)
for the optional local fallback. `KEY` is a Nix secret key
file (`NAME:BASE64`) private to the user; its public half must be listed
under `lock_keys`. The lock is serialized, signed over
`vug.lock/v1\n<lock_digest>`, revalidated, and only then renamed over the
existing lock. The same inputs give a byte-identical lock.

A package with `overlay` is read from the registry checkout passed as
`--registry ID=DIR`: the checkout must be clean at the overlay's
`registry_rev`, and `digest` is the SHA-256 of the RFC 8785 JSON object that
maps every tracked file to its SHA-256. The package metadata in
`packages/<shard>/<record>/package.star` must match the system, attribute path,
outputs and allowed visibility. The selected `versions/<version>.star`
must match the nixpkgs revision. The [package recipe](record.md#package-metadata)
is applied at its full nixpkgs attribute path so dependent packages evaluated
from the overlaid set use it. Its outputs are resolved from the same caches.

Before writing, the closure is realised in the CI store and
every ELF file under `bin/` and `libexec/` of each locked output is checked as
one process: following `PT_INTERP`, `DT_NEEDED` and `RPATH`/`RUNPATH`, each
SONAME must come from a single store path. A `DT_RUNPATH` tag, even an empty
one, disables `DT_RPATH`. An entry the search paths do not find is satisfied
only by a SONAME already loaded along its own chain of loaders, or by the
interpreter's directory, whose library is then checked in turn. A store
object that does not parse as ELF fails the check; scripts under `bin/` are
not processes of their own. A package may declare
`plugins = [{"output": "lib", "path": "lib/plugin.so"}]` (default `[]`), each
a clean relative path in one of its declared outputs; `vug record lock` copies
them to `[attributes.<id>]` in `vug.lock` and checks every process of that
output, or the plugins alone when the output has no executables, as loading
them together. Executables are found recursively under `bin/` and `libexec/`,
following symlinked directories once, and one SONAME must come from one file. The libraries an FHS profile maps under
`usr/lib*` must likewise provide each SONAME from one store path.

A target that cannot be locked fails with `detail.classification`:
`evaluation_refused` (evaluation threw, for example an unfree or insecure
package that is not permitted), `not_built` (a package output is in no
trusted cache), `redistribution_denied` (as `not_built`, for a package whose
license does not allow redistribution), `cache_missing` (a closure reference
is in no trusted cache; code `CACHE_MISSING`), or `unavailable_unknown` (a
cache could not be reached).

## Command-scoped FHS

A command with `fhs_profile` runs, through `vug home run --command ID`, in a
bubblewrap namespace with new user, PID and network namespaces, `/proc`, a minimal
`/dev`, private `/tmp` and `/dev/shm`, and the profile's locked
`runtime_x86_64` mappings read-only under `/usr` (`/lib64`, `/lib`, `/bin`
and `/sbin` are links into `/usr`). The host root and `HOME` are not bound:
the store paths (the whole `/nix/store` for `nix-daemon`, only the closure
for `vug-owned`), a fixed set of `/etc` files (users, groups, name
resolution, time zone, certificates, fonts), and the generation are
read-only, and `HOME` is an empty private directory. The environment is
cleared except for terminal and locale variables; `PATH` is the
generation's `bin`, `/usr/bin` and `/bin`. Commands without `fhs_profile`
run on the host. The network namespace has only a loopback
interface unless the command binds `network`.

Before any command starts, `home run` and `home dev` revalidate the
generation's lock (`declaration_digest`, `lock_digest`, `lock_signature`)
against `trust.toml`; with `vug-owned` they also rehash every locked store
path against its `nar_hash` and [fetch damaged ones again](cache.md). A `local_executable` must match its SHA-256 and
be an ELF program. A mapping whose `from` resolves, through links, outside
the locked store paths is refused. Normal `vug-owned` runs keep the host's
`/nix/var/nix/daemon-socket` visible.

Each `bind` entry adds one host resource and its variable, after checking
that it is a socket (user sockets must belong to the user and not be
links):

| Bind | Host resource |
| --- | --- |
| `project-ro`, `project-rw` | The declaration directory, read-only or writable; the working directory. Bound before all other paths. Refused when it is `/`, contains `HOME`, or overlaps the trust policy, the state directory, the private store, the systemd user configuration or `$XDG_RUNTIME_DIR`. |
| `network` | The host's network namespace. |
| `x11` | `/tmp/.X11-unix/X<n>` for a local `DISPLAY`, and a private `XAUTHORITY`. |
| `wayland` | `$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY`. |
| `dbus` | The session bus `unix:path=` socket (default `$XDG_RUNTIME_DIR/bus`). |
| `gpu` | `/dev/dri/renderD*` and `/run/opengl-driver`. |
| `tmux` | The socket named by `TMUX`. |
| `ssh-agent` | `SSH_AUTH_SOCK`. |
| `docker` | The `unix://` `DOCKER_HOST` or `/run/docker.sock`. |
| `nix-daemon` | `/nix/var/nix/daemon-socket/socket`, with `NIX_REMOTE=daemon`. |
| `host-tmp` | A private `vug-<uid>` directory under `TMPDIR` (or `/tmp`), as `VUG_HOST_TMP`. |

A missing or foreign resource aborts with `PRECONDITIONS_CHANGED` before the
command starts. 32-bit FHS (Steam) is out of scope; use `steam-run`.
