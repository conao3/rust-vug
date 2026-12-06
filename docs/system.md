# NixOS observation and switching

Build the NixOS toplevel with your system's build workflow, then pass its
absolute `/nix/store` path to vug. The OS workflow starts with that built
generation and uses local store data. vug does not evaluate or build the OS.

```sh
candidate="$(readlink -f ./result)"
vug plan --os-candidate "$candidate"
vug switch --os-candidate "$candidate" --dry-run
vug switch --os-candidate "$candidate"
```

The runtime flag lets you preview or switch each new OS candidate without
editing `vug.star` or regenerating the signed Home lockfile. The Home plan
still uses its existing declaration and lock. You can also supply a built
toplevel as `os.candidate` in `vug.star`. If both inputs are present, their
paths must match. An invalid or conflicting path returns 254.

With no candidate or one matching `/run/current-system`, the switch reports
OS status `unchanged` and makes zero sudo calls. For a different candidate,
`vug plan` and `vug switch --dry-run` observe changed units and return 254 if
any protected change lacks a matching `--allow-protected UNIT`. An allowed
change appears in `vug plan` as `os_observation`. With no OS change, that field
is `null`.

For a real switch, vug sets the NixOS system profile and runs the candidate's
`switch-to-configuration switch` through sudo before applying Home. An OS
failure skips Home and returns 255. After an OS success, the detached Home
operation records the OS outcome alongside its own result. Use
`vug home status --operation ID` to inspect both if Home fails.

## NixOS candidate observation

`vug system observe-os --candidate STORE_PATH [--dry-activate]` runs on Linux with a NixOS generation at `/run/current-system`. Pass the exact path of an already built NixOS toplevel in `/nix/store`, not a `result` symlink. The command does not evaluate, build, or switch either generation. Its default mode only reads the local Nix daemon, store files, and available systemd managers; it always reports JSON.

- `static_diff` compares the two local store closures (excluding the toplevels themselves) and the contents of their system and user unit trees. It reports unit definitions, masks, aliases, per-unit drop-ins and dependency links. Shared drop-ins are listed separately; their effective precedence is not predicted. Only reachable managers are listed with a timestamp and UID; the user manager is for the invoking UID only. A changed NixOS user `tmux-server.service` is protected and blocked, with an unknown restart prediction. vug cannot override its restart policy.
- `dry_activate` is `not_requested` unless you pass `--dry-activate`. This mode requires root and a root-owned, non-symlink regular file at `/etc/vug-observe-os.allow` that group and others cannot write. The administrator adds one exact, reviewed toplevel path per line (blank lines and `#` comments are allowed). Only approve candidates whose activation scripts and pre-switch checks you trust to run as root. vug calls the candidate's `bin/switch-to-configuration dry-activate` and returns its output and exit code. Dry activation uses privileged `/run/nixos` state, takes the switch lock and runs pre-switch checks. The candidate’s `switch-to-configuration-ng` can exit after reporting system actions, before enumerating user unit actions. If the child fails, vug still prints the report and exits with status `255`.
- `unobservable_effects` explains how to check effects the report cannot predict, including arbitrary activation script effects, swapfiles, Docker Compose workloads, other UIDs and runtime generators.
