use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use clap::{Args, Subcommand};
use serde_json::{Value, json};
use vug::declaration::Backend;
use vug::nix_cache::StorePath;
use vug::starlark::{read_beneath, sha256};

use crate::environment::{self as env, Checked, E, Failure, Host};
use crate::environment_fhs as fhs;
use crate::environment_files::private_dir;
use crate::environment_host as host;
use crate::environment_lock::{Lock, Trust};
use crate::environment_operation as operation;

#[derive(Subcommand)]
pub enum HomeCommands {
    /// Produce a read-only, reproducible change plan.
    Plan(PlanArgs),
    /// Apply an existing plan using an independent user service.
    Apply {
        #[arg(long)]
        plan: PathBuf,
        #[arg(long)]
        wait: bool,
    },
    /// Report a profile or operation's status.
    #[command(group(clap::ArgGroup::new("selector").required(true).args(["operation", "profile"])))]
    Status {
        #[arg(long)]
        operation: Option<String>,
        #[arg(long)]
        profile: Option<String>,
    },
    /// Produce a plan to return to a retained generation.
    Rollback {
        #[command(flatten)]
        plan: PlanArgs,
        #[arg(long)]
        generation: u64,
    },
    /// Resume recovery for a stopped operation.
    Recover {
        #[arg(long)]
        operation: String,
        #[arg(long)]
        wait: bool,
    },
    /// Invoke a shell or command with the active generation on PATH.
    Dev {
        #[arg(long, default_value = "vug.star")]
        file: PathBuf,
        #[arg(last = true)]
        argv: Vec<OsString>,
    },
    /// Run a command from the applied declaration.
    Run {
        #[arg(long, default_value = "vug.star")]
        file: PathBuf,
        #[arg(long)]
        command: String,
        #[arg(last = true)]
        argv: Vec<OsString>,
    },
}

#[derive(Args)]
pub struct PlanArgs {
    #[arg(long, default_value = "vug.star")]
    file: PathBuf,
    #[arg(long)]
    lock: Option<PathBuf>,
    #[arg(long)]
    allow_protected: Vec<String>,
}

#[derive(Args)]
pub struct GcArgs {
    #[arg(long)]
    profile: String,
    #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u64).range(1..))]
    keep: u64,
    #[arg(long)]
    apply: bool,
}

#[derive(Args)]
pub struct DoctorArgs {
    #[arg(long, default_value = "vug.star")]
    file: PathBuf,
}

pub type Output = Result<(Option<Value>, i32), E>;

pub fn home_command(command: &HomeCommands) -> Output {
    let host = Host::local()?;
    match command {
        HomeCommands::Plan(args) => plan(&host, args, None),
        HomeCommands::Rollback {
            plan: args,
            generation,
        } => plan(&host, args, Some(*generation)),
        HomeCommands::Apply { plan, wait } => {
            operation::apply(&host, plan, *wait).map(|(v, code)| (Some(v), code))
        }
        HomeCommands::Status { operation, profile } => {
            operation::status(&host, operation.as_deref(), profile.as_deref()).map(|v| (Some(v), 0))
        }
        HomeCommands::Recover { operation, wait } => {
            operation::recover(&host, operation, *wait).map(|(v, code)| (Some(v), code))
        }
        HomeCommands::Dev { file, argv } => run(&host, file, None, argv).map(|code| (None, code)),
        HomeCommands::Run {
            file,
            command,
            argv,
        } => run(&host, file, Some(command), argv).map(|code| (None, code)),
    }
}

fn plan(host: &Host, args: &PlanArgs, generation: Option<u64>) -> Output {
    let plan = env::plan(
        host,
        &args.file,
        args.lock.as_deref(),
        generation,
        args.allow_protected.clone(),
    )?;
    Ok((Some(serde_json::to_value(plan).map_err(Failure::io)?), 0))
}

pub fn lease(dir: &Path) -> Result<File, E> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join("lease"))
        .map_err(Failure::io)?;
    if !file.metadata().map_err(Failure::io)?.is_file() {
        return Err(Failure::invalid("invalid generation lease"));
    }
    Ok(file)
}

fn run(host: &Host, file: &Path, name: Option<&str>, argv: &[OsString]) -> Result<i32, E> {
    let (decl, _) = env::evaluate(file, &host.ctx)?;
    decl.check_target(&host.ctx).map_err(Failure::invalid)?;
    let (generation, manifest, _lease) = {
        let _state = host.exclusive()?;
        let n = host
            .current(&decl.profile.id)?
            .ok_or_else(|| Failure::invalid("profile has no applied generation"))?;
        let generation = host.generation(&decl.profile.id, n)?;
        let manifest = env::manifest(host, &decl.profile.id, n)?;
        manifest
            .declaration
            .check_target(&host.ctx)
            .map_err(Failure::invalid)?;
        if manifest.declaration.digest().map_err(Failure::invalid)?
            != decl.digest().map_err(Failure::invalid)?
        {
            return Err(Failure::invalid(
                "declaration differs from the applied generation",
            ));
        }
        let lease = lease(&generation)?;
        lease.lock_shared().map_err(Failure::io)?;
        let trust = Trust::load(&host.trust, host.uid).map_err(Failure::invalid)?;
        manifest
            .lock
            .clone()
            .validate(&manifest.declaration, &trust)
            .map_err(|e| Failure::preconditions(format!("applied lock rejected: {e}")))?;
        (generation, manifest, lease)
    };
    let backend = manifest.declaration.profile.store_backend;
    let mut extra = vec![];
    let mut held_local = None;
    let mut fhs = None;
    let program = if let Some(name) = name {
        let command = manifest
            .declaration
            .commands
            .get(name)
            .ok_or_else(|| Failure::invalid("unknown declared command"))?;
        fhs = command
            .fhs_profile
            .clone()
            .map(|profile| (profile, command.bind.clone()));
        extra.extend(command.args.iter().map(OsString::from));
        if let (Some(package), Some(output), Some(executable)) =
            (&command.package, &command.output, &command.executable)
        {
            Path::new(manifest.lock.output(package, output))
                .join(executable)
                .into_os_string()
        } else if let (Some(local), Some(expected)) = (&command.local_executable, &command.sha256) {
            let root = file
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            let bytes =
                read_beneath(root, Path::new(local), 64 * 1024 * 1024).map_err(Failure::invalid)?;
            if &sha256(&bytes) != expected {
                return Err(Failure::invalid("local executable digest mismatch"));
            }
            if !elf_executable(&bytes) {
                return Err(Failure::invalid("local executable is not an ELF program"));
            }
            let mut local = tempfile::NamedTempFile::new().map_err(Failure::io)?;
            use std::{io::Write as _, os::unix::fs::PermissionsExt as _};
            local.write_all(&bytes).map_err(Failure::io)?;
            local
                .as_file()
                .set_permissions(fs::Permissions::from_mode(0o700))
                .map_err(Failure::io)?;
            held_local = Some(local.into_temp_path());
            held_local.as_ref().unwrap().as_os_str().to_owned()
        } else {
            return Err(Failure::invalid("invalid applied command"));
        }
    } else if let Some(program) = argv.first() {
        program.clone()
    } else {
        std::env::var_os("SHELL").unwrap_or_else(|| OsString::from("/bin/sh"))
    };
    if backend != Backend::NixDaemon {
        verify_used(host, &manifest.lock)?;
    }
    let rest = if name.is_some() || argv.is_empty() {
        argv
    } else {
        &argv[1..]
    };
    let paths = std::iter::once(generation.join("bin"))
        .chain(
            std::env::var_os("PATH")
                .as_deref()
                .into_iter()
                .flat_map(std::env::split_paths),
        )
        .collect::<Vec<_>>();
    let joined = std::env::join_paths(paths).map_err(Failure::io)?;
    let mut command = if let Some((profile, binds)) = &fhs {
        let store = if backend == Backend::NixDaemon {
            vec![(PathBuf::from("/nix/store"), PathBuf::from("/nix/store"))]
        } else {
            manifest
                .lock
                .closure
                .keys()
                .map(|path| {
                    let logical = PathBuf::from(path);
                    (operation::actual_store(host, backend, &logical), logical)
                })
                .collect()
        };
        let mappings = manifest.lock.fhs_profiles[profile]
            .runtime_x86_64
            .iter()
            .map(|m| {
                (
                    operation::actual_store(host, backend, Path::new(&m.store_path)).join(&m.from),
                    m.to.clone(),
                )
            })
            .collect();
        let project = file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .canonicalize()
            .map_err(Failure::io)?;
        let inner = std::env::join_paths([
            generation.join("bin"),
            PathBuf::from("/usr/bin"),
            PathBuf::from("/bin"),
        ])
        .map_err(Failure::io)?;
        let roots = manifest
            .lock
            .closure
            .keys()
            .map(|path| {
                let logical = PathBuf::from(path);
                (operation::actual_store(host, backend, &logical), logical)
            })
            .collect();
        let sandbox = fhs::Sandbox {
            store,
            mappings,
            roots,
            extra: std::iter::once(generation.clone())
                .chain(held_local.as_ref().map(|p| p.to_path_buf()))
                .collect(),
            binds,
            project,
            home: host.home.clone(),
            uid: host.uid,
            path: inner,
        };
        let mut command = fhs::command(&host::bwrap()?, &sandbox, &|k| std::env::var_os(k))?;
        command.arg("--").arg(&program);
        command
    } else if backend == Backend::NixDaemon {
        Command::new(&program)
    } else {
        let mut command = mount_command(host, &manifest)?;
        command.arg("--").arg(&program);
        command
    };
    let status = command
        .args(extra)
        .args(rest)
        .env("PATH", joined)
        .status()
        .map_err(Failure::io)?;
    drop(held_local);
    Ok(host::unix_exit(status))
}

/// An ELF executable or shared object; scripts and other formats are refused.
fn elf_executable(bytes: &[u8]) -> bool {
    bytes.len() >= 64
        && bytes.starts_with(b"\x7fELF")
        && matches!(bytes[4], 1 | 2)
        && matches!(bytes[5], 1 | 2)
        && bytes[6] == 1
        && {
            let kind = if bytes[5] == 1 {
                u16::from_le_bytes([bytes[16], bytes[17]])
            } else {
                u16::from_be_bytes([bytes[16], bytes[17]])
            };
            matches!(kind, 2 | 3)
        }
}

/// Re-hashes every private-store path a run can reach before it starts.
fn verify_used(host: &Host, lock: &Lock) -> Result<(), E> {
    for (path, entry) in &lock.closure {
        let actual = operation::actual_store(host, Backend::VugOwned, Path::new(path));
        vug::nix_cache::verify_installed(&actual, &entry.nar_hash, entry.nar_size)
            .map_err(Failure::preconditions)?;
    }
    Ok(())
}

pub fn mount_command(host: &Host, manifest: &env::Manifest) -> Result<Command, E> {
    let bwrap = host::bwrap()?;
    let mut command = Command::new(bwrap);
    command.args([
        "--unshare-user",
        "--die-with-parent",
        "--bind",
        "/",
        "/",
        "--tmpfs",
        "/nix",
        "--dir",
        "/nix/store",
        "--bind-try",
        "/nix/var/nix/daemon-socket",
        "/nix/var/nix/daemon-socket",
    ]);
    for path in manifest.lock.closure.keys() {
        command
            .arg("--ro-bind")
            .arg(operation::actual_store(
                host,
                Backend::VugOwned,
                Path::new(path),
            ))
            .arg(path);
    }
    Ok(command)
}

pub fn doctor_command(args: &DoctorArgs) -> Output {
    let host = Host::local()?;
    let checked = Checked::load(&host, &args.file, None);
    let trust_state = diagnostic(checked.as_ref().map(|_| ()));
    let store = match checked
        .as_ref()
        .map(|i| i.declaration.profile.store_backend)
    {
        Ok(Backend::NixDaemon) => {
            match host::command(
                host::nix(),
                &["store", "info", "--store", "daemon", "--json"],
            ) {
                Ok(info) => match serde_json::from_str::<Value>(&info)
                    .ok()
                    .and_then(|v| v["trusted"].as_bool())
                {
                    Some(false) => "passed",
                    Some(true) => "failed",
                    None => "unknown",
                },
                Err(_) => "unknown",
            }
        }
        Ok(Backend::VugOwned) => match private_dir(&host.store, host.uid, false) {
            Ok(true) => "passed",
            Ok(false) => "unknown",
            Err(error) => diagnostic(Err(&error)),
        },
        _ => "unknown",
    };
    let gc_roots = checked.as_ref().ok().map_or("unknown", |checked| {
        let id = &checked.declaration.profile.id;
        match host.current(id) {
            Ok(Some(n)) => diagnostic(
                env::manifest(&host, id, n)
                    .and_then(|manifest| operation::verify_roots(&host, id, n, &manifest))
                    .and_then(|()| {
                        if checked.declaration.profile.store_backend == Backend::NixDaemon {
                            operation::verify_daemon_roots(
                                &host,
                                id,
                                n,
                                Path::new("/nix/var/nix/gcroots/auto"),
                            )
                        } else {
                            Ok(())
                        }
                    })
                    .as_ref()
                    .map(|_| ()),
            ),
            Ok(None) => "unknown",
            Err(error) => diagnostic(Err(&error)),
        }
    });
    let linger = diagnostic(host::require_linger(&host.ctx.user).as_ref().map(|_| ()));
    let namespace = match host::bwrap().map(Command::new).ok().and_then(|mut c| {
        c.args(["--unshare-user", "--ro-bind", "/", "/", "--", "/bin/true"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()
    }) {
        Some(result) if result.success() => "passed",
        Some(_) => "failed",
        None => "unknown",
    };
    Ok((
        Some(
            json!({"schema_version":1, "checks":{"host":"passed", "uid":"passed", "signature_policy": trust_state,
        "store":store, "gc_roots":gc_roots, "linger":linger, "fhs_namespace":namespace}}),
        ),
        0,
    ))
}

fn diagnostic(result: Result<(), &E>) -> &'static str {
    match result {
        Ok(()) => "passed",
        Err(e) if e.exit == crate::version::failure_status() => "failed",
        Err(_) => "unknown",
    }
}

fn dirs(path: &Path) -> Result<Vec<(String, PathBuf)>, E> {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(Failure::io(e)),
    };
    let mut entries = entries
        .map(|item| {
            let item = item.map_err(Failure::io)?;
            if !item.file_type().map_err(Failure::io)?.is_dir() {
                return Err(Failure::invalid("unsafe state directory entry"));
            }
            let name = item
                .file_name()
                .into_string()
                .map_err(|_| Failure::invalid("non-UTF-8 state directory entry"))?;
            Ok((name, item.path()))
        })
        .collect::<Result<Vec<_>, E>>()?;
    entries.sort_by(|(a, _), (b, _)| a.cmp(b));
    Ok(entries)
}

pub fn gc_command(args: &GcArgs) -> Output {
    let host = Host::local()?;
    let profile = host.profile(&args.profile)?;
    if !args.apply && !host.state.exists() {
        host.check_store()?;
        return Ok((
            Some(
                json!({"schema_version":1, "retained_generations":[], "removed_generations":[], "removed_paths":[], "applied":false}),
            ),
            0,
        ));
    }
    let _state = host.exclusive()?;
    let store_bound = host.check_store()?;
    let mut owned = BTreeSet::<StorePath>::new();
    let mut current_drop = Vec::new();
    let mut current_keep = Vec::new();
    for (id, profile_path) in dirs(&host.state.join("profiles"))? {
        let mut generations = dirs(&profile_path.join("generations"))?
            .into_iter()
            .map(|(name, path)| {
                let n = name.parse::<u64>().map_err(Failure::invalid)?;
                if n.to_string() != name || n == 0 {
                    return Err(Failure::invalid("invalid generation directory"));
                }
                Ok((n, path))
            })
            .collect::<Result<Vec<_>, E>>()?;
        generations.sort_by_key(|(n, _)| *n);
        let selected = profile == profile_path;
        let mut needed = operation::needed_generations(&host, &id)?;
        let mut leases = Vec::new();
        let mut retained = 0_u64;
        for (n, dir) in generations.iter().rev() {
            if selected {
                if args.apply || dir.join("lease").exists() {
                    let lease = lease(dir)?;
                    match lease.try_lock() {
                        Ok(()) => leases.push(lease),
                        Err(std::fs::TryLockError::WouldBlock) => {
                            needed.insert(*n);
                        }
                        Err(std::fs::TryLockError::Error(error)) => return Err(Failure::io(error)),
                    }
                }
                if retained < args.keep && dir.join("manifest.json").is_file() {
                    needed.insert(*n);
                    retained += 1;
                }
            } else {
                needed.insert(*n);
            }
        }
        let mut pending: Vec<_> = needed.iter().copied().collect();
        let manifests: BTreeSet<_> = generations
            .iter()
            .filter(|(_, dir)| dir.join("manifest.json").is_file())
            .map(|(n, _)| *n)
            .collect();
        while let Some(n) = pending.pop() {
            if !manifests.contains(&n) {
                continue;
            }
            for unit in env::manifest(&host, &id, n)?.units.into_values() {
                if needed.insert(unit.generation) {
                    pending.push(unit.generation);
                }
            }
        }
        for (n, dir) in generations {
            if needed.contains(&n) {
                if selected {
                    current_keep.push(n);
                }
                if dir.join("roots").exists() {
                    for root in fs::read_dir(dir.join("roots")).map_err(Failure::io)? {
                        let target = fs::read_link(root.map_err(Failure::io)?.path())
                            .map_err(Failure::io)?;
                        if let Ok(name) = target.strip_prefix(&host.store) {
                            owned.insert(
                                crate::environment_lock::store_path(&format!(
                                    "/nix/store/{}",
                                    name.display()
                                ))
                                .map_err(Failure::invalid)?,
                            );
                        }
                    }
                }
            } else if selected {
                current_drop.push(n);
                if args.apply {
                    crate::environment_credentials::collect(&host, &id, n)?;
                    fs::remove_dir_all(dir).map_err(Failure::io)?;
                }
            }
        }
    }
    let removed_paths = if store_bound {
        vug::nix_cache::collect_garbage(&host.store, &owned, !args.apply)
            .map_err(Failure::io)?
            .1
    } else {
        vec![]
    };
    Ok((
        Some(
            json!({"schema_version":1, "retained_generations":current_keep, "removed_generations":current_drop,
        "removed_paths":removed_paths, "applied":args.apply}),
        ),
        0,
    ))
}

#[cfg(test)]
mod tests {
    use super::elf_executable;

    #[test]
    fn local_executables_must_be_elf() {
        let own = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        assert!(elf_executable(&own));
        assert!(!elf_executable(b"#!/bin/sh\necho hi\n"));
        let mut object = own[..64].to_vec();
        object[16] = 1;
        object[17] = 0;
        assert!(!elf_executable(&object));
        assert!(!elf_executable(&own[..32]));
    }
}
