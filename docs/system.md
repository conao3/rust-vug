# NixOS observation and switching

`vug switch` plans Home first and reads the optional `os` declaration.
Set `os.candidate` to an already built NixOS toplevel. An omitted
candidate or one matching `/run/current-system` leaves OS status
`unchanged` and requires no sudo calls. For a different candidate, vug
observes changed units and refuses protected changes unless each affected
unit is named with `--allow-protected UNIT`.

`vug switch --dry-run` reports the Home plan, OS observation and warnings
without applying changes. For a real switch, vug sets the NixOS system
profile and runs the candidate's `switch-to-configuration switch` through
sudo. An OS failure skips Home and returns 255. After an OS success, the
detached Home operation records the OS outcome alongside its own result.
Use `vug home status --operation ID` to inspect both if Home fails.
The optional `os.postprocess` is included in the observation.

## NixOS candidate observation

`vug system observe-os --candidate STORE_PATH [--postprocess ID] [--dry-activate]` runs on Linux with a NixOS generation at `/run/current-system`. Pass the exact path of an already built NixOS toplevel in `/nix/store`, not a `result` symlink. The command does not evaluate, build, or switch either generation. Its default mode only reads the local Nix daemon, store files, and available systemd managers; it always reports JSON.

- `static_diff` compares the two local store closures (excluding the toplevels themselves) and the contents of their system and user unit trees. It reports unit definitions, masks, aliases, per-unit drop-ins and dependency links. Shared drop-ins are listed separately; their effective precedence is not predicted. Only reachable managers are listed with a timestamp and UID; the user manager is for the invoking UID only. A changed NixOS user `tmux-server.service` is protected and blocked, with an unknown restart prediction. vug cannot override its restart policy.
- `dry_activate` is `not_requested` unless you pass `--dry-activate`. This mode requires root and a root-owned, non-symlink regular file at `/etc/vug-observe-os.allow` that group and others cannot write. The administrator adds one exact, reviewed toplevel path per line (blank lines and `#` comments are allowed). Only approve candidates whose activation scripts and pre-switch checks you trust to run as root. vug calls the candidate's `bin/switch-to-configuration dry-activate` and returns its output and exit code. Dry activation uses privileged `/run/nixos` state, takes the switch lock and runs pre-switch checks. The pinned nixpkgs implementation exits the system branch without observing user unit actions. If the child fails, vug still prints the report and exits with status `255`.
- `makefile_postprocess` reports the operations of `nixos-configuration:make-switch` without running them. To check the version, provision the applicable Makefile at `/etc/vug/observe-os/Makefile`. If the SHA-256 does not match the registered version, the file is unavailable, or the ID is not registered, the status is `unknown`.
- `unobservable_effects` explains how to check effects the report cannot predict, including arbitrary activation script effects, swapfiles, Docker Compose workloads, other UIDs and runtime generators.
