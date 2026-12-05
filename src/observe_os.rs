use crate::{input_failure, version};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};
use vug::fetch::{sha256_file, sha256_reader};
use vug::nix_cache::StorePath;

type Failure = (i32, String);
type Units = BTreeMap<String, BTreeMap<String, Value>>;

const STORE: &str = "/nix/store";
const CURRENT: &str = "/run/current-system";
const NIX_STORE: &str = "/run/current-system/sw/bin/nix-store";
const SYSTEMCTL: &str = "/run/current-system/sw/bin/systemctl";
const ALLOWLIST: &str = "/etc/vug-observe-os.allow";
const POSTPROCESS_ID: &str = "nixos-configuration:make-switch";
const POSTPROCESS_MAKEFILE: &str = "/etc/vug/observe-os/Makefile";
const POSTPROCESS_SHA256: &str = "5966bca6d83af75887c2ebfd1505b029bb19b09c85182dcd470a713f7f5ff97e";
const SCOPES: [&str; 2] = ["system", "user"];
const UNIT_TYPES: [&str; 11] = [
    "automount",
    "device",
    "mount",
    "path",
    "scope",
    "service",
    "slice",
    "socket",
    "swap",
    "target",
    "timer",
];

fn other(error: impl ToString) -> Failure {
    (version::other_status(), error.to_string())
}

pub(crate) fn run(
    candidate: &str,
    postprocess: Option<&str>,
    dry_requested: bool,
) -> Result<(Value, i32), Failure> {
    let candidate = candidate.parse::<StorePath>().map_err(input_failure)?;
    if dry_requested {
        authorize_dry(&candidate)?;
    }
    let current = Path::new(CURRENT);
    let store = Path::new(STORE);
    let candidate_path = Path::new(candidate.as_str());
    let static_diff = observe_static(current, &candidate, store, closure, observe_manager)?;
    let (dry, status) = if dry_requested {
        let switch = checked_switch(candidate_path, store)?;
        dry_activate(&switch)
    } else {
        (json!({ "status": "not_requested" }), 0)
    };
    Ok((
        json!({
            "static_diff": static_diff,
            "dry_activate": dry,
            "makefile_postprocess": report_postprocess(
                postprocess, Path::new(POSTPROCESS_MAKEFILE), POSTPROCESS_SHA256
            ),
            "unobservable_effects": unobservable_effects(),
        }),
        status,
    ))
}

pub(crate) fn current_system() -> Result<String, Failure> {
    Ok(read_generation(Path::new(CURRENT), Path::new(STORE))?.to_string())
}

pub(crate) fn switch_system(from: &str, to: &str) -> Result<i32, Failure> {
    if current_system()? != from {
        return Err(other("the running OS changed before switch"));
    }
    let store = Path::new(STORE);
    let candidate = to.parse::<StorePath>().map_err(input_failure)?;
    let switch = checked_switch(Path::new(candidate.as_str()), store)?;
    let nix_env = Path::new(from).join("sw/bin/nix-env");
    let sudo = if Path::new("/run/wrappers/bin/sudo")
        .metadata()
        .is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
    {
        "/run/wrappers/bin/sudo"
    } else {
        "sudo"
    };
    for (program, args) in [
        (
            nix_env.as_path(),
            &["--profile", "/nix/var/nix/profiles/system", "--set", to][..],
        ),
        (switch.as_path(), &["switch"][..]),
    ] {
        let result = Command::new(sudo)
            .arg("--")
            .arg(program)
            .args(args)
            .stdin(Stdio::inherit())
            .stderr(Stdio::inherit())
            .output()
            .map_err(other)?;
        if !result.stdout.is_empty() {
            use std::io::Write as _;
            let _ = io::stderr().write_all(&result.stdout);
        }
        if !result.status.success() {
            return Ok(crate::environment_host::unix_exit(result.status));
        }
    }
    Ok(0)
}

fn read_generation(current: &Path, store: &Path) -> Result<StorePath, Failure> {
    let path = fs::canonicalize(current)
        .map_err(|error| other(format!("cannot resolve {}: {error}", current.display())))?;
    let relative = path
        .strip_prefix(store)
        .map_err(|_| other("running generation is not in the Nix store"))?;
    let relative = relative
        .to_str()
        .ok_or_else(|| other("running generation path is not UTF-8"))?;
    format!("{STORE}/{relative}").parse().map_err(other)
}

fn observe_static(
    current: &Path,
    candidate: &StorePath,
    store: &Path,
    query: impl Fn(&StorePath) -> Result<BTreeSet<StorePath>, Failure>,
    manager: impl Fn(&str, &BTreeSet<&str>) -> Option<Value>,
) -> Result<Value, Failure> {
    validate_toplevel(&store.join(candidate.basename()), store)?;
    let from = read_generation(current, store)?;
    let diff = static_diff(&from, candidate, store, query, manager)?;
    if read_generation(current, store)? != from {
        return Err(other("the running generation changed during observation"));
    }
    Ok(diff)
}

fn validate_toplevel(path: &Path, store: &Path) -> Result<(), Failure> {
    let resolved = path.canonicalize().map_err(|error| {
        let message = format!("cannot resolve candidate {}: {error}", path.display());
        if error.kind() == io::ErrorKind::NotFound {
            input_failure(message)
        } else {
            other(message)
        }
    })?;
    if resolved != path {
        return Err(input_failure(
            "candidate must be a direct Nix store toplevel, not a symlink".to_owned(),
        ));
    }
    for scope in SCOPES {
        let units = path.join("etc/systemd").join(scope);
        let valid = fs::canonicalize(units).and_then(|resolved| {
            Ok(resolved.starts_with(store) && fs::metadata(resolved)?.is_dir())
        });
        match valid {
            Ok(true) => {}
            Ok(false) => {
                return Err(input_failure(format!(
                    "candidate has no NixOS {scope} unit directory inside the Nix store"
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(input_failure(format!(
                    "candidate has no NixOS {scope} unit directory"
                )));
            }
            Err(error) => return Err(other(error)),
        }
    }
    Ok(())
}

fn closure(path: &StorePath) -> Result<BTreeSet<StorePath>, Failure> {
    let output = Command::new(NIX_STORE)
        .env_clear()
        .args([
            "--store",
            "daemon",
            "--query",
            "--requisites",
            path.as_str(),
        ])
        .output()
        .map_err(|error| other(format!("nix-store: {error}")))?;
    if !output.status.success() {
        return Err(other(format!(
            "cannot read local store closure for {path}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let paths = std::str::from_utf8(&output.stdout)
        .map_err(other)?
        .lines()
        .map(str::parse)
        .collect::<Result<BTreeSet<_>, _>>()
        .map_err(other)?;
    if !paths.contains(path) {
        return Err(other(format!("store closure did not include {path}")));
    }
    Ok(paths)
}

fn static_diff(
    from: &StorePath,
    candidate: &StorePath,
    store: &Path,
    query: impl Fn(&StorePath) -> Result<BTreeSet<StorePath>, Failure>,
    manager: impl Fn(&str, &BTreeSet<&str>) -> Option<Value>,
) -> Result<Value, Failure> {
    let from_paths = query(from)?;
    let candidate_paths = if from == candidate {
        from_paths.clone()
    } else {
        query(candidate)?
    };
    let mut changes = Vec::new();
    let mut shared_drop_ins = Vec::new();
    let mut observations = Vec::new();
    for scope in SCOPES {
        let (old, old_shared) = units(&store.join(from.basename()), scope, store)?;
        let (new, new_shared) = if from == candidate {
            (old.clone(), old_shared.clone())
        } else {
            units(&store.join(candidate.basename()), scope, store)?
        };
        let names: BTreeSet<_> = old.keys().chain(new.keys()).collect();
        let mut changed = BTreeSet::new();
        for name in names {
            let before = old.get(name);
            let after = new.get(name);
            if before == after {
                continue;
            }
            changed.insert(name.as_str());
            let protected = scope == "user" && name == "tmux-server.service";
            changes.push(json!({
                "name": name,
                "scope": scope,
                "owner": "nixos",
                "change": if before.is_none() { "added" }
                    else if after.is_none() { "removed" }
                    else { "modified" },
                "before": before,
                "after": after,
                "protected": protected,
                "guard": if protected { "blocked" } else { "observe_only" },
                "restart_prediction": "unknown",
                "can_override_restart_policy": false,
            }));
        }
        for selector in old_shared
            .keys()
            .chain(new_shared.keys())
            .collect::<BTreeSet<_>>()
        {
            let before = old_shared.get(selector);
            let after = new_shared.get(selector);
            if before != after {
                shared_drop_ins.push(json!({
                    "scope": scope, "selector": selector, "before": before, "after": after
                }));
            }
        }
        if let Some(observation) = manager(scope, &changed) {
            observations.push(observation);
        }
    }
    Ok(json!({
        "from_toplevel": from.as_str(),
        "candidate_toplevel": candidate.as_str(),
        "packages": {
            "basis": "local_store_closure",
            "added": candidate_paths.difference(&from_paths)
                .filter(|path| *path != candidate).map(StorePath::as_str).collect::<Vec<_>>(),
            "removed": from_paths.difference(&candidate_paths)
                .filter(|path| *path != from).map(StorePath::as_str).collect::<Vec<_>>(),
        },
        "units": changes,
        "shared_drop_ins": shared_drop_ins,
        "runtime_observations": observations,
    }))
}

fn is_unit(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(stem, suffix)| !stem.is_empty() && UNIT_TYPES.contains(&suffix))
}

fn store_directory(path: &Path, store: &Path) -> io::Result<fs::ReadDir> {
    let resolved = path.canonicalize()?;
    if !resolved.starts_with(store) {
        return Err(io::Error::other("unit directory is outside the Nix store"));
    }
    fs::read_dir(resolved)
}

fn units(toplevel: &Path, scope: &str, store: &Path) -> Result<(Units, Units), Failure> {
    let dir = toplevel.join("etc/systemd").join(scope);
    read_units(&dir, store)
        .map_err(|error| other(format!("cannot read {}: {error}", dir.display())))
}

fn file_name(entry: &fs::DirEntry) -> io::Result<String> {
    entry
        .file_name()
        .into_string()
        .map_err(|_| io::Error::other("unit entry name is not UTF-8"))
}

fn read_units(dir: &Path, store: &Path) -> io::Result<(Units, Units)> {
    let mut units = Units::new();
    let mut shared = Units::new();
    for entry in store_directory(dir, store)? {
        let entry = entry?;
        let name = file_name(&entry)?;
        if is_unit(&name) {
            let value = definition(&entry.path(), store)?;
            if let Some(target) = value["alias"].as_str() {
                units
                    .entry(target.to_owned())
                    .or_default()
                    .insert(format!("aliases/{name}"), value.clone());
            }
            units.entry(name.clone()).or_default().insert(name, value);
            continue;
        }
        let Some((unit, kind @ ("d" | "wants" | "requires" | "upholds"))) = name.rsplit_once('.')
        else {
            continue;
        };
        let items = if kind == "d"
            && (UNIT_TYPES.contains(&unit)
                || (is_unit(unit) && unit.contains("@."))
                || (is_unit(unit) && unit.contains("-.")))
        {
            &mut shared
        } else if is_unit(unit) {
            &mut units
        } else {
            continue;
        };
        for item in store_directory(&entry.path(), store)? {
            let item = item?;
            let file = file_name(&item)?;
            if (kind == "d" && file.ends_with(".conf")) || (kind != "d" && is_unit(&file)) {
                let path = item.path();
                let value = if kind == "d" {
                    definition(&path, store)?
                } else if item.file_type()?.is_symlink() {
                    let link = json!({ "target": fs::read_link(&path)? });
                    if file != unit {
                        items
                            .entry(file.clone())
                            .or_default()
                            .insert(format!("dependents/{name}/{file}"), link.clone());
                    }
                    link
                } else {
                    continue;
                };
                items
                    .entry(unit.to_owned())
                    .or_default()
                    .insert(format!("{name}/{file}"), value);
            }
        }
    }
    Ok((units, shared))
}

fn definition(path: &Path, store: &Path) -> io::Result<Value> {
    let target = match fs::read_link(path) {
        Ok(target) => Some(target),
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => None,
        Err(error) => return Err(error),
    };
    let resolved = match path.canonicalize() {
        Ok(resolved) => resolved,
        Err(error) if error.kind() == io::ErrorKind::NotFound && target.is_some() => {
            return Ok(json!({ "kind": "unresolved", "target": target }));
        }
        Err(error) => return Err(error),
    };
    if resolved == Path::new("/dev/null") {
        return Ok(json!({ "kind": "masked" }));
    }
    if !resolved.starts_with(store) {
        return Ok(json!({ "kind": "outside_store", "target": target }));
    }
    let metadata = fs::metadata(&resolved)?;
    if !metadata.is_file() {
        return Err(io::Error::other("unit definition is not a regular file"));
    }
    let name = path.file_name().and_then(|name| name.to_str());
    if metadata.len() == 0 && name.is_some_and(is_unit) {
        return Ok(json!({ "kind": "masked" }));
    }
    let alias = target.as_ref().and_then(|target| {
        let name = name?;
        let target_name = target.file_name()?.to_str()?;
        if !is_unit(name) || !is_unit(target_name) || target_name == name {
            return None;
        }
        let dir = path.parent()?.canonicalize().ok()?;
        let target_dir = dir.join(target).parent()?.canonicalize().ok()?;
        (target_dir == dir).then_some(target_name)
    });
    let digest = sha256_file(&resolved)?;
    Ok(json!({ "kind": "definition", "sha256": digest, "alias": alias }))
}

fn observe_manager(scope: &str, changed: &BTreeSet<&str>) -> Option<Value> {
    let uid = if scope == "system" {
        0
    } else {
        unsafe { libc::geteuid() }
    };
    let output = Command::new(SYSTEMCTL)
        .env_clear()
        .args([
            if scope == "system" {
                "--system"
            } else {
                "--user"
            },
            "--all",
            "--plain",
            "--full",
            "--no-legend",
            "--no-pager",
            "list-units",
        ])
        .env("LC_ALL", "C")
        .env("SYSTEMD_COLORS", "0")
        .env("SYSTEMD_URLIFY", "0")
        .env("XDG_RUNTIME_DIR", format!("/run/user/{uid}"))
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let output = std::str::from_utf8(&output.stdout).ok()?;
    let units = output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let unit = fields.next()?;
            changed.contains(unit).then_some(())?;
            Some(json!({
                "name": unit,
                "load_state": fields.next()?,
                "active_state": fields.next()?,
                "sub_state": fields.next()?,
            }))
        })
        .collect::<Vec<_>>();
    let observed_at = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(json!({
        "scope": scope, "uid": uid, "observed_at_unix_seconds": observed_at, "loaded_units": units
    }))
}

fn authorize_dry(candidate: &StorePath) -> Result<(), Failure> {
    if unsafe { libc::geteuid() } != 0 {
        return Err(input_failure(
            "--dry-activate requires administrator privileges".to_owned(),
        ));
    }
    let denied =
        |reason: &str| input_failure(format!("dry-activate denied: {ALLOWLIST}: {reason}"));
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(ALLOWLIST)
        .map_err(|error| denied(&error.to_string()))?;
    let metadata = file.metadata().map_err(other)?;
    if !metadata.is_file() || !root_controls(&metadata) {
        return Err(denied(
            "expected a root-owned regular file not writable by group or others",
        ));
    }
    let mut list = String::new();
    file.take(65_537).read_to_string(&mut list).map_err(other)?;
    if list.len() > 65_536 {
        return Err(denied("file is larger than 64 KiB"));
    }
    match listed_candidate(&list, candidate) {
        Ok(true) => Ok(()),
        Ok(false) => Err(denied("candidate is not on the administrator allowlist")),
        Err(error) => Err(denied(&error)),
    }
}

fn listed_candidate(list: &str, candidate: &StorePath) -> Result<bool, String> {
    let mut listed = false;
    for line in list.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        listed |= &line.parse::<StorePath>()? == candidate;
    }
    Ok(listed)
}

fn root_controls(metadata: &fs::Metadata) -> bool {
    metadata.uid() == 0 && metadata.mode() & 0o022 == 0
}

fn checked_switch(candidate: &Path, store: &Path) -> Result<PathBuf, Failure> {
    let bin = candidate.join("bin");
    let switch = bin.join("switch-to-configuration");
    let reject = || input_failure("candidate has no trusted switch-to-configuration".to_owned());
    for dir in [candidate, &bin] {
        let metadata = dir.symlink_metadata().map_err(|_| reject())?;
        if !metadata.is_dir() || !root_controls(&metadata) {
            return Err(reject());
        }
    }
    let resolved = switch.canonicalize().map_err(|_| reject())?;
    let metadata = resolved.metadata().map_err(|_| reject())?;
    if !resolved.starts_with(store)
        || !metadata.is_file()
        || !root_controls(&metadata)
        || metadata.mode() & 0o111 == 0
    {
        return Err(reject());
    }
    Ok(switch)
}

fn dry_activate(switch: &Path) -> (Value, i32) {
    let mut report = json!({
        "status": "failed",
        "exit_code": null,
        "system_stdout": "",
        "system_stderr": "",
        "unobserved": ["user_unit_actions", "activation_script_side_effects"],
        "limitations": [
            "dry-activate uses privileged /run/nixos state, takes the switch lock and runs pre-switch checks.",
            "At nixpkgs e713fda5ec9fad59317d86214b1ee646a11896ea, switch-to-configuration-ng returns from the system branch before enumerating user units."
        ]
    });
    match Command::new(switch)
        .arg("dry-activate")
        .current_dir("/")
        .env_clear()
        .env("HOME", "/root")
        .env("PATH", "/run/current-system/sw/bin")
        .output()
    {
        Ok(output) => {
            report["exit_code"] = json!(output.status.code());
            report["signal"] = json!(output.status.signal());
            report["system_stdout"] = json!(String::from_utf8_lossy(&output.stdout));
            report["system_stderr"] = json!(String::from_utf8_lossy(&output.stderr));
            if output.status.success() {
                report["status"] = json!("completed");
                return (report, 0);
            }
        }
        Err(error) => report["error"] = json!(error.to_string()),
    }
    (report, version::other_status())
}

fn report_postprocess(id: Option<&str>, makefile: &Path, expected: &str) -> Value {
    let Some(id) = id else {
        return json!({ "status": "not_requested" });
    };
    if id != POSTPROCESS_ID {
        return json!({ "status": "unknown", "id": id, "reason": "unregistered_id" });
    }
    let digest = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(makefile)
        .and_then(|file| {
            let metadata = file.metadata()?;
            if !metadata.is_file() || metadata.len() > 1024 * 1024 {
                return Err(io::Error::other("expected a regular Makefile up to 1 MiB"));
            }
            sha256_reader(file.take(1024 * 1024 + 1))
        });
    match digest {
        Ok(digest) if digest == expected => json!({
            "status": "registered",
            "id": id,
            "sha256": digest,
            "operations": [
                "systemctl --user daemon-reload",
                "systemctl --user restart timers.target",
                "stop xfce4-appfinder",
                "send USR1 to sxhkd",
                "display settings warnings"
            ]
        }),
        Ok(digest) => json!({
            "status": "unknown", "id": id, "reason": "version_mismatch",
            "sha256": digest, "registered_sha256": expected
        }),
        Err(_) => json!({
            "status": "unknown", "id": id, "reason": "makefile_unavailable",
            "registered_sha256": expected
        }),
    }
}

fn unobservable_effects() -> Value {
    json!([
        {
            "effect": "activation_script_application_state",
            "reason": "Static files cannot describe arbitrary activation script side effects.",
            "verification": "Review activation scripts and check application state in an isolated VM."
        },
        {
            "effect": "swapfile_operations",
            "reason": "A generation diff cannot show which swap operations activation will complete.",
            "verification": "Inspect the swap configuration and compare swapon --show in an isolated VM."
        },
        {
            "effect": "docker_compose_stops",
            "reason": "Restarting Docker may stop Compose workloads; the unit definition cannot show their state.",
            "verification": "Compare Docker and Compose workload status before and after activation in an isolated VM."
        },
        {
            "effect": "unobserved_user_units",
            "reason": "Other UIDs and managers not reached are not queried. A loaded unit snapshot is not a restart prediction.",
            "verification": "Check systemctl --user list-units in each relevant user's session."
        },
        {
            "effect": "runtime_generators",
            "reason": "Unit generators, instance expansion and shared drop-in precedence are resolved by systemd at runtime.",
            "verification": "Inspect the effective units and generator output in an isolated VM."
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    const FROM: &str = "/nix/store/00000000000000000000000000000000-nixos-system-old";
    const TO: &str = "/nix/store/11111111111111111111111111111111-nixos-system-new";
    const BASE_PACKAGE: &str = "/nix/store/22222222222222222222222222222222-base";
    const NEW_PACKAGE: &str = "/nix/store/33333333333333333333333333333333-new";

    fn write(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    #[test]
    fn unchanged_and_tmux_only_candidates_do_not_change_running_state() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let current = tmp.path().join("current-system");
        let from: StorePath = FROM.parse().unwrap();
        let to: StorePath = TO.parse().unwrap();
        for (generation, command) in [(&from, "old-tmux"), (&to, "new-tmux")] {
            let system = store.join(generation.basename());
            write(&system.join("etc/systemd/system/boot.target"), "[Unit]\n");
            write(
                &system.join("etc/systemd/user/tmux-server.service.d/overrides.conf"),
                &format!("[Service]\nExecStart=/example/bin/{command}\n"),
            );
            write(&system.join("bin/switch-to-configuration"), "not run");
        }
        symlink(store.join(from.basename()), &current).unwrap();
        let runtime = tmp.path().join("runtime");
        write(&runtime, "PID=415\nInvocationID=example\ntmux=work,test\n");
        let snapshot = || {
            (
                fs::read_link(&current).unwrap(),
                fs::read(&runtime).unwrap(),
            )
        };
        let before = snapshot();
        let query = |path: &StorePath| {
            Ok(BTreeSet::from([
                path.clone(),
                BASE_PACKAGE.parse().unwrap(),
            ]))
        };
        let manager = |scope: &str, changed: &BTreeSet<&str>| {
            (scope == "user").then(|| json!({
                "uid": 1000, "scope": scope, "observed_at_unix_seconds": 1, "loaded_units": changed,
            }))
        };

        let same = observe_static(&current, &from, &store, query, manager).unwrap();
        assert_eq!(same["units"], json!([]));
        assert_eq!(same["packages"]["added"], json!([]));
        assert_eq!(same["packages"]["removed"], json!([]));
        assert_eq!(snapshot(), before);

        let diff = observe_static(&current, &to, &store, query, manager).unwrap();
        assert_eq!(diff["from_toplevel"], FROM);
        assert_eq!(diff["candidate_toplevel"], TO);
        let units = diff["units"].as_array().unwrap();
        assert_eq!(units.len(), 1);
        assert_eq!(units[0]["name"], "tmux-server.service");
        assert_eq!(units[0]["scope"], "user");
        assert_eq!(units[0]["owner"], "nixos");
        assert_eq!(units[0]["change"], "modified");
        assert_eq!(units[0]["protected"], true);
        assert_eq!(units[0]["guard"], "blocked");
        assert_eq!(units[0]["restart_prediction"], "unknown");
        assert_eq!(units[0]["can_override_restart_policy"], false);
        assert_ne!(units[0]["before"], units[0]["after"]);
        assert_eq!(diff["runtime_observations"].as_array().unwrap().len(), 1);
        assert_eq!(diff["runtime_observations"][0]["uid"], 1000);
        assert_eq!(snapshot(), before);

        let package_diff = observe_static(
            &current,
            &to,
            &store,
            |path| {
                let package = if path == &from {
                    BASE_PACKAGE
                } else {
                    NEW_PACKAGE
                };
                Ok(BTreeSet::from([path.clone(), package.parse().unwrap()]))
            },
            |_, _| None,
        )
        .unwrap();
        assert_eq!(package_diff["packages"]["added"], json!([NEW_PACKAGE]));
        assert_eq!(package_diff["packages"]["removed"], json!([BASE_PACKAGE]));
        assert_eq!(package_diff["runtime_observations"], json!([]));
    }

    #[test]
    fn a_zero_length_main_unit_is_masked_but_an_empty_drop_in_is_not() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path();
        let unit = store.join("example.service");
        let drop_in = store.join("example.service.d/override.conf");
        write(&unit, "");
        write(&drop_in, "");
        assert_eq!(definition(&unit, store).unwrap()["kind"], "masked");
        assert_eq!(definition(&drop_in, store).unwrap()["kind"], "definition");
        fs::remove_file(&unit).unwrap();
        symlink("/dev/null", &unit).unwrap();
        assert_eq!(definition(&unit, store).unwrap()["kind"], "masked");
    }

    #[test]
    fn unit_aliases_are_names_and_drop_ins_are_not_aliases() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path();
        let target = store.join("target.service");
        write(&target, "[Service]\n");
        let alias = store.join("alias.service");
        symlink(&target, &alias).unwrap();
        let drop_in = store.join("override.conf");
        symlink(&target, &drop_in).unwrap();
        assert_eq!(
            definition(&alias, store).unwrap()["alias"],
            "target.service"
        );
        assert!(definition(&drop_in, store).unwrap()["alias"].is_null());
    }

    #[test]
    fn a_link_to_an_external_definition_does_not_create_an_alias_target() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path();
        let external = store.join("package/real.service");
        write(&external, "[Service]\n");
        let units = store.join("systemd/user");
        fs::create_dir_all(&units).unwrap();
        symlink(&external, units.join("linked.service")).unwrap();
        let (units, _) = read_units(&units, store).unwrap();
        assert_eq!(units.len(), 1);
        assert!(units["linked.service"]["linked.service"]["alias"].is_null());
    }

    #[test]
    fn tmux_link_only_changes_flag_the_protected_unit() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path();
        let from: StorePath = FROM.parse().unwrap();
        let to: StorePath = TO.parse().unwrap();
        let user_units = |path: &StorePath| store.join(path.basename()).join("etc/systemd/user");
        let tmux = "tmux-server.service";
        for generation in [&from, &to] {
            write(&user_units(generation).join(tmux), "[Service]\n");
            fs::create_dir_all(user_units(generation).with_file_name("system")).unwrap();
        }
        let user = user_units(&to);
        let check = |part: &str| {
            let diff = static_diff(
                &from,
                &to,
                store,
                |path| Ok(BTreeSet::from([path.clone()])),
                |_, _| None,
            )
            .unwrap();
            let units = diff["units"].as_array().unwrap();
            let changed = units.iter().find(|unit| unit["name"] == tmux).unwrap();
            assert_eq!(changed["change"], "modified");
            assert_eq!(changed["guard"], "blocked");
            assert!(changed["after"].get(part).is_some());
        };
        let alias = user.join("tmux-alias.service");
        symlink(tmux, &alias).unwrap();
        check("aliases/tmux-alias.service");
        fs::remove_file(alias).unwrap();
        for kind in ["wants", "requires", "upholds"] {
            let dir = user.join(format!("default.target.{kind}"));
            fs::create_dir(&dir).unwrap();
            symlink(format!("../{tmux}"), dir.join(tmux)).unwrap();
            check(&format!("dependents/default.target.{kind}/{tmux}"));
            fs::remove_file(dir.join(tmux)).unwrap();
        }
    }

    #[test]
    fn registration_requires_matching_makefile_and_never_runs_it() {
        let tmp = tempfile::tempdir().unwrap();
        let makefile = tmp.path().join("Makefile");
        let content = "switch:\n\ttouch sentinel\n";
        let expected = sha256_reader(content.as_bytes()).unwrap();
        let report = |id| report_postprocess(id, &makefile, &expected);
        assert_eq!(report(None)["status"], "not_requested");
        assert_eq!(report(Some("other"))["reason"], "unregistered_id");
        assert_eq!(
            report(Some(POSTPROCESS_ID))["reason"],
            "makefile_unavailable"
        );
        write(&makefile, content);
        let registered = report(Some(POSTPROCESS_ID));
        assert_eq!(registered["status"], "registered");
        assert_eq!(registered["sha256"], expected);
        assert_eq!(
            registered["operations"],
            json!([
                "systemctl --user daemon-reload",
                "systemctl --user restart timers.target",
                "stop xfce4-appfinder",
                "send USR1 to sxhkd",
                "display settings warnings"
            ])
        );
        assert!(!tmp.path().join("sentinel").exists());
        write(&makefile, "changed");
        assert_eq!(report(Some(POSTPROCESS_ID))["reason"], "version_mismatch");
        assert!(report(Some(POSTPROCESS_ID)).get("operations").is_none());
    }

    #[test]
    fn dry_allowlist_requires_exact_built_store_path() {
        let candidate = TO.parse().unwrap();
        assert_eq!(
            listed_candidate(&format!("# approved\n{TO}\n\n"), &candidate),
            Ok(true)
        );
        assert_eq!(listed_candidate(FROM, &candidate), Ok(false));
        assert_eq!(
            listed_candidate(&format!("{TO}-different"), &candidate),
            Ok(false)
        );
        assert!(listed_candidate(&format!("{TO}\n{TO}/bin"), &candidate).is_err());
    }

    #[test]
    fn dry_command_passes_only_dry_activate_and_keeps_failure_output() {
        let tmp = tempfile::tempdir().unwrap();
        let launcher = tmp.path().join("switch-to-configuration");
        write(
            &launcher,
            "#!/bin/sh\nprintf '%s:%s' \"$#\" \"$1\"\nprintf 'pre-switch check' >&2\nexit 7\n",
        );
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o755)).unwrap();
        let (report, status) = dry_activate(&launcher);
        assert_eq!(report["status"], "failed");
        assert_eq!(report["system_stdout"], "1:dry-activate");
        assert_eq!(report["system_stderr"], "pre-switch check");
        assert_eq!(report["exit_code"], 7);
        assert_eq!(report["unobserved"][0], "user_unit_actions");
        assert_eq!(status, version::other_status());
    }
}
