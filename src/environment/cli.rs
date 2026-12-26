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

use crate::environment::fhs;
use crate::environment::host;
use crate::environment::lock::Trust;
use crate::environment::operation;
use crate::environment::{self as env, Checked, E, Failure, Host, tools};

#[derive(Subcommand)]
pub enum HomeCommands {
    /// Produce a read-only, reproducible change plan.
    Plan(HomePlanArgs),
    /// Verify a declaration's signed lock and local inputs without planning or applying.
    Verify {
        /// Path to the declaration file.
        #[arg(long, default_value = "vug.star")]
        file: PathBuf,
        /// Path to the signed lock file (default: vug.lock next to the declaration).
        #[arg(long)]
        lock: Option<PathBuf>,
    },
    /// Apply an existing plan using an independent user service.
    Apply {
        /// Path to the saved plan JSON file.
        #[arg(long)]
        plan: PathBuf,
        /// Wait for the detached apply worker to finish.
        #[arg(long)]
        wait: bool,
    },
    /// Report a profile or operation's status.
    #[command(group(clap::ArgGroup::new("selector").required(true).args(["operation", "profile"])))]
    Status {
        /// Operation ID to inspect.
        #[arg(long)]
        operation: Option<String>,
        /// Profile ID to inspect.
        #[arg(long)]
        profile: Option<String>,
    },
    /// Produce a plan to return to a retained generation.
    Rollback {
        #[command(flatten)]
        plan: HomePlanArgs,
        /// Retained generation number to roll back to.
        #[arg(long)]
        generation: u64,
    },
    /// Resume recovery for a stopped operation.
    Recover {
        /// Operation ID to recover.
        #[arg(long)]
        operation: String,
        /// Wait for the detached recovery worker to finish.
        #[arg(long)]
        wait: bool,
    },
    /// Invoke a shell or command with the active generation on PATH.
    Dev {
        /// Path to the declaration file.
        #[arg(long, default_value = "vug.star")]
        file: PathBuf,
        /// Command and arguments to run inside the environment.
        #[arg(last = true)]
        argv: Vec<OsString>,
    },
    /// Run a command from the applied declaration.
    Run {
        /// Path to the declaration file.
        #[arg(long, default_value = "vug.star")]
        file: PathBuf,
        /// Declared command ID to execute.
        #[arg(long)]
        command: String,
        /// Arguments passed to the declared command.
        #[arg(last = true)]
        argv: Vec<OsString>,
    },
}

#[derive(Args)]
pub struct HomePlanArgs {
    /// Path to the declaration file.
    #[arg(long, default_value = "vug.star")]
    file: PathBuf,
    /// Path to the signed lock file (default: vug.lock next to the declaration).
    #[arg(long)]
    lock: Option<PathBuf>,
    /// Protected unit name allowed to change in this plan (repeatable).
    #[arg(long)]
    allow_protected: Vec<String>,
}

#[derive(Args)]
pub struct PlanArgs {
    #[command(flatten)]
    home: HomePlanArgs,
    /// Absolute store path of an already built NixOS toplevel.
    #[arg(long, value_name = "STORE_PATH")]
    os_candidate: Option<String>,
}

#[derive(Args)]
pub struct SwitchArgs {
    #[command(flatten)]
    plan: PlanArgs,
    /// Print the combined plan without switching anything.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Args)]
pub struct GcArgs {
    /// Profile ID whose generations to inspect or collect.
    #[arg(long)]
    profile: String,
    /// Number of recent generations and finished operations to keep (minimum 1).
    #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u64).range(1..))]
    keep: u64,
    /// Delete unreferenced generations, old operation records and owned store paths instead of dry-running.
    #[arg(long)]
    apply: bool,
}

#[derive(Args)]
pub struct DoctorArgs {
    /// Path to the declaration file.
    #[arg(long, default_value = "vug.star")]
    file: PathBuf,
}

pub type Output = Result<(Option<Value>, i32), E>;

pub fn home_command(command: &HomeCommands) -> Output {
    let host = Host::local()?;
    match command {
        HomeCommands::Plan(args) => plan(&host, args, None),
        HomeCommands::Verify { file, lock } => verify(&host, file, lock.as_deref()),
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

fn plan(host: &Host, args: &HomePlanArgs, generation: Option<u64>) -> Output {
    let plan = env::plan::plan(
        host,
        &args.file,
        args.lock.as_deref(),
        generation,
        args.allow_protected.clone(),
    )?;
    Ok((Some(serde_json::to_value(plan).map_err(Failure::io)?), 0))
}

fn verify(host: &Host, file: &Path, lock: Option<&Path>) -> Output {
    let checked = Checked::load(host, file, lock)?;
    Ok((
        Some(json!({
            "schema_version": 1,
            "state": "verified",
            "profile": checked.declaration.profile.id,
            "store_backend": checked.declaration.profile.store_backend,
            "declaration_digest": checked.lock.declaration_digest,
            "lock_digest": checked.lock.lock_digest,
            "lock_key_name": checked.lock.lock_key_name,
            "packages": checked.lock.attributes.len(),
            "runtime_tools": checked.lock.runtime.len(),
            "closure_paths": checked.objects.len(),
            "local_build_paths": checked.lock.closure.values().filter(|entry| entry.local_build).count(),
        })),
        0,
    ))
}

impl PlanArgs {
    fn candidate(&self) -> Result<Option<StorePath>, E> {
        self.os_candidate
            .as_deref()
            .map(str::parse)
            .transpose()
            .map_err(Failure::invalid)
    }

    fn combined_plan(
        &self,
        host: &Host,
        candidate: Option<StorePath>,
    ) -> Result<(env::Plan, Option<StorePath>, BTreeSet<String>), E> {
        env::switch_plan(
            host,
            &self.home.file,
            self.home.lock.as_deref(),
            &self.home.allow_protected,
            candidate,
        )
    }
}

pub fn plan_command(args: &PlanArgs) -> Output {
    let candidate = args.candidate()?;
    let host = Host::local()?;
    let (plan, os, guarded) = args.combined_plan(&host, candidate)?;
    let plan = plan_with_os(
        plan,
        os.as_ref(),
        &guarded,
        &args.home.allow_protected,
        current_system,
        observe_candidate,
    )?;
    Ok((Some(serde_json::to_value(plan).map_err(Failure::io)?), 0))
}

pub fn switch_command(args: &SwitchArgs) -> Output {
    let candidate = args.plan.candidate()?;
    let host = Host::local()?;
    let (plan, os, guarded) = args.plan.combined_plan(&host, candidate)?;
    switch(
        plan,
        os.as_ref(),
        (args.dry_run, &args.plan.home.allow_protected, &guarded),
        (current_system, observe_candidate),
        |from, to| {
            let _guard = host.exclusive()?;
            crate::observe_os::switch_system(from, to).map_err(os_error)
        },
        |plan, os| operation::apply_plan(&host, plan, true, Some(os)),
    )
}

fn current_system() -> Result<String, E> {
    crate::observe_os::current_system().map_err(os_error)
}

fn observe_candidate(candidate: &StorePath) -> Result<Value, E> {
    crate::observe_os::run(candidate, false)
        .map(|(report, _)| report)
        .map_err(os_error)
}

fn os_error((code, message): (i32, String)) -> E {
    if code == crate::version::failure_status() {
        Failure::invalid(message)
    } else {
        Failure::io(message)
    }
}

struct OsPlan {
    from: Option<String>,
    report: Option<Value>,
    blocked: Vec<String>,
}

impl OsPlan {
    fn new(
        os: Option<&StorePath>,
        protected: &BTreeSet<String>,
        allow: &[String],
        home_allow: &BTreeSet<String>,
        current: impl FnOnce() -> Result<String, E>,
        observe: impl FnOnce(&StorePath) -> Result<Value, E>,
    ) -> Result<Self, E> {
        let from = os.map(|_| current()).transpose()?;
        let mut report = None;
        let mut blocked = vec![];
        let mut used = home_allow.clone();
        if let Some(os) = os
            && from.as_deref() != Some(os.as_str())
        {
            let observation = observe(os)?;
            if observation["static_diff"]["from_toplevel"].as_str() != from.as_deref() {
                return Err(Failure::preconditions(
                    "the running OS changed during observation",
                ));
            }
            let units = observation["static_diff"]["units"]
                .as_array()
                .ok_or_else(|| Failure::io("invalid OS unit observation"))?;
            for unit in units {
                let name = unit["name"]
                    .as_str()
                    .ok_or_else(|| Failure::io("invalid observed unit"))?;
                if protected.contains(name) || unit["guard"] == "blocked" {
                    if allow.iter().any(|allowed| allowed == name) {
                        used.insert(name.to_owned());
                    } else {
                        blocked.push(name.to_owned());
                    }
                }
            }
            blocked.sort();
            blocked.dedup();
            report = Some(observation);
        }
        if allow.iter().any(|name| !used.contains(name)) {
            return Err(Failure::invalid(
                "protected override must name a managed Home unit or a protected OS change",
            ));
        }
        Ok(Self {
            from,
            report,
            blocked,
        })
    }
}

fn plan_with_os(
    mut plan: env::Plan,
    os: Option<&StorePath>,
    protected: &BTreeSet<String>,
    allow: &[String],
    current: impl FnOnce() -> Result<String, E>,
    observe: impl FnOnce(&StorePath) -> Result<Value, E>,
) -> Result<env::Plan, E> {
    let os_plan = OsPlan::new(
        os,
        protected,
        allow,
        &plan.fixed.allow_protected,
        current,
        observe,
    )?;
    if !os_plan.blocked.is_empty() {
        let mut error = Failure::invalid(format!(
            "protected OS change: {}",
            os_plan.blocked.join(", ")
        ));
        error.detail = json!({"blocked_units": os_plan.blocked});
        return Err(error);
    }
    plan.os_observation = os_plan.report.unwrap_or(Value::Null);
    Ok(plan)
}

fn switch(
    plan: env::Plan,
    os: Option<&StorePath>,
    (dry_run, allow, guarded): (bool, &[String], &BTreeSet<String>),
    (current, observe): (
        impl FnOnce() -> Result<String, E>,
        impl FnOnce(&StorePath) -> Result<Value, E>,
    ),
    switch_os: impl FnOnce(&str, &str) -> Result<i32, E>,
    apply_home: impl FnOnce(&env::Plan, &Value) -> Result<(Value, i32), E>,
) -> Output {
    let warnings = &plan.warnings;
    let os_plan = OsPlan::new(
        os,
        guarded,
        allow,
        &plan.fixed.allow_protected,
        current,
        observe,
    )?;
    let to = os.map(StorePath::as_str);
    let from = os_plan.from.as_deref();
    let mut os = json!({"status": "unchanged", "from": from, "to": to});
    if let Some(report) = os_plan.report {
        os["status"] = json!("planned");
        os["observation"] = report;
    }
    if !os_plan.blocked.is_empty() {
        os["status"] = json!("blocked");
        os["blocked_units"] = json!(os_plan.blocked);
        return Ok((
            Some(json!({
                "schema_version": 1, "dry_run": dry_run, "os": os, "home": {"status": "skipped"},
                "warnings": warnings,
            })),
            crate::version::failure_status(),
        ));
    }
    if dry_run {
        return Ok((
            Some(json!({
                "schema_version": 1, "dry_run": true, "os": os, "home": plan, "warnings": warnings,
            })),
            0,
        ));
    }
    if let Err(error) = plan.ensure_ready() {
        return Ok((
            Some(json!({
                "schema_version": 1, "os": os, "home": error.json(), "warnings": warnings,
            })),
            error.exit,
        ));
    }
    if os["status"] == "planned" {
        match switch_os(from.unwrap(), to.unwrap()) {
            Ok(0) => {
                os["status"] = json!("switched");
                os["exit_code"] = json!(0);
            }
            Ok(code) => {
                os["status"] = json!("failed");
                os["exit_code"] = json!(code);
            }
            Err(error) => {
                os["status"] = json!("failed");
                os["error"] = json!(error.message);
            }
        }
        if os["status"] == "failed" {
            return Ok((
                Some(json!({
                    "schema_version": 1, "os": os, "home": {"status": "skipped"}, "warnings": warnings,
                })),
                crate::version::other_status(),
            ));
        }
    }
    let (home, exit) = apply_home(&plan, &os).unwrap_or_else(|error| (error.json(), error.exit));
    Ok((
        Some(json!({
            "schema_version": 1, "os": os, "home": home, "warnings": warnings,
        })),
        exit,
    ))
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
    let (generation, manifest, trust, objects, _lease) = {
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
        let objects = manifest
            .lock
            .clone()
            .validate(&manifest.declaration, &trust)
            .map_err(|e| Failure::preconditions(format!("applied lock rejected: {e}")))?;
        (generation, manifest, trust, objects, lease)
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
        // Every private-store path the run can reach is hashed before it starts.
        host::repair_objects(
            host,
            &manifest.declaration.profile,
            &manifest.lock,
            &trust,
            &objects,
        )?;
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
            protected: fhs::protected_paths(host),
        };
        let mut command = fhs::command(&tools::bwrap()?, &sandbox, &|k| std::env::var_os(k))?;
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

pub fn mount_command(host: &Host, manifest: &env::Manifest) -> Result<Command, E> {
    let bwrap = tools::bwrap()?;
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
            match tools::nix().and_then(|nix| {
                host::command(&nix, &["store", "info", "--store", "daemon", "--json"])
            }) {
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
        Ok(Backend::VugOwned) => match host.check_store() {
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
    let namespace = match tools::bwrap().map(Command::new).ok().and_then(|mut c| {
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
                json!({"schema_version":1, "retained_generations":[], "removed_generations":[], "removed_operations":[], "removed_paths":[], "applied":false}),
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
                                crate::environment::lock::store_path(&format!(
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
                    crate::environment::credentials::collect(&host, &id, n)?;
                    fs::remove_dir_all(dir).map_err(Failure::io)?;
                }
            }
        }
    }
    let keep = usize::try_from(args.keep).unwrap_or(usize::MAX);
    let removed_operations = operation::prune_operations(&host, &args.profile, keep, args.apply)?;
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
        "removed_operations":removed_operations, "removed_paths":removed_paths, "applied":args.apply}),
        ),
        0,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn switch_fixture() -> env::Plan {
        serde_json::from_value(json!({
            "schema_version": 1,
            "kind": "apply",
            "plan_id": "fixture",
            "state": "ready",
            "code": null,
            "fixed": {
                "profile": {"host": "example", "uid": 1, "id": "example", "kind": "home", "backend": "nix-daemon"},
                "inputs": {"declaration": "vug.star", "loaded_modules": [], "lock": "vug.lock"},
                "declaration_digest": "",
                "lock_digest": "",
                "host_policy_digest": "",
                "from_generation": null,
                "to_generation": 1,
                "forward": true,
                "allow_protected": [],
                "outputs": [], "files": [], "units": [],
                "preconditions_scope": {"files": [], "units": [], "reserved_generation": 1},
                "preconditions": "",
            },
            "estimates": null, "os_observation": null, "warnings": ["fixture warning"],
        })).unwrap()
    }

    const CURRENT: &str = "/nix/store/00000000000000000000000000000000-nixos-current";
    const CANDIDATE: &str = "/nix/store/11111111111111111111111111111111-nixos-candidate";

    fn os_args(candidate: &str) -> PlanArgs {
        PlanArgs {
            home: HomePlanArgs {
                file: "vug.star".into(),
                lock: None,
                allow_protected: vec![],
            },
            os_candidate: Some(candidate.into()),
        }
    }

    fn current() -> Result<String, E> {
        Ok(CURRENT.into())
    }

    #[test]
    fn matching_os_does_not_observe_or_invoke_the_switch_runner() {
        let os = os_args(CURRENT).candidate().unwrap().unwrap();
        let (value, status) = switch(
            switch_fixture(),
            Some(&os),
            (false, &[], &BTreeSet::new()),
            (current, |_| panic!("unchanged OS observation")),
            |_, _| panic!("unchanged OS switch"),
            |_, os| {
                assert_eq!(os["status"], "unchanged");
                Ok((json!({"state": "succeeded"}), 0))
            },
        )
        .unwrap();
        assert_eq!(status, 0);
        let value = value.unwrap();
        assert_eq!(value["home"]["state"], "succeeded");
        assert_eq!(value["warnings"], json!(["fixture warning"]));
    }

    fn observed_with_tmux(candidate: &StorePath) -> Result<Value, E> {
        assert_eq!(candidate.as_str(), CANDIDATE);
        Ok(json!({"static_diff": {"from_toplevel": CURRENT, "units": [
            {"name": "tmux-server.service", "guard": "blocked"}
        ]}}))
    }

    #[test]
    fn protected_os_change_aborts_before_either_runner() {
        let os = os_args(CANDIDATE).candidate().unwrap().unwrap();
        let (value, status) = switch(
            switch_fixture(),
            Some(&os),
            (false, &[], &BTreeSet::new()),
            (current, observed_with_tmux),
            |_, _| panic!("blocked OS switch"),
            |_, _| panic!("blocked Home apply"),
        )
        .unwrap();
        assert_eq!(status, 254);
        assert_eq!(
            value.unwrap()["os"]["blocked_units"],
            json!(["tmux-server.service"])
        );
    }

    #[test]
    fn dry_run_observes_allowed_os_change_without_switching() {
        let os = os_args(CANDIDATE).candidate().unwrap().unwrap();
        let (value, status) = switch(
            switch_fixture(),
            Some(&os),
            (true, &["tmux-server.service".into()], &BTreeSet::new()),
            (current, observed_with_tmux),
            |_, _| panic!("dry-run OS switch"),
            |_, _| panic!("dry-run Home apply"),
        )
        .unwrap();
        assert_eq!(status, 0);
        let value = value.unwrap();
        assert_eq!(value["os"]["status"], "planned");
        assert_eq!(value["os"]["observation"], observed_with_tmux(&os).unwrap());
        assert_eq!(value["home"]["kind"], "apply");
    }

    #[test]
    fn plan_observes_os_changes_and_enforces_protection() {
        let protected = BTreeSet::new();
        let unchanged = os_args(CURRENT).candidate().unwrap().unwrap();
        let plan = plan_with_os(
            switch_fixture(),
            Some(&unchanged),
            &protected,
            &[],
            current,
            |_| panic!("unchanged OS observation"),
        )
        .unwrap();
        assert!(plan.os_observation.is_null());

        let changed = os_args(CANDIDATE).candidate().unwrap().unwrap();
        let observe = |allow: &[String]| {
            plan_with_os(
                switch_fixture(),
                Some(&changed),
                &protected,
                allow,
                current,
                observed_with_tmux,
            )
        };
        let blocked = observe(&[]).unwrap_err();
        assert_eq!(blocked.exit, 254);
        assert_eq!(
            blocked.detail["blocked_units"],
            json!(["tmux-server.service"])
        );
        let plan = observe(&["tmux-server.service".into()]).unwrap();
        assert_eq!(plan.os_observation, observed_with_tmux(&changed).unwrap());
        assert!(plan.fixed.allow_protected.is_empty());
        assert_eq!(plan.plan_id, "fixture");
    }

    #[test]
    fn os_and_home_failures_keep_distinct_results() {
        let candidate = os_args(CANDIDATE).candidate().unwrap().unwrap();
        let allow = ["tmux-server.service".into()];
        let guarded = BTreeSet::new();
        let run = |os_exit| {
            let os_ran = std::cell::Cell::new(false);
            switch(
                switch_fixture(),
                Some(&candidate),
                (false, &allow, &guarded),
                (current, observed_with_tmux),
                |from, to| {
                    assert_eq!((from, to), (CURRENT, CANDIDATE));
                    os_ran.set(true);
                    Ok(os_exit)
                },
                |_, os| {
                    assert!(os_ran.get(), "Home apply ran before OS switch");
                    assert_eq!(os_exit, 0, "Home apply ran after OS failure");
                    assert_eq!(os["status"], "switched");
                    Ok((json!({"state": "aborted"}), 254))
                },
            )
            .unwrap()
        };
        let (failed, status) = run(17);
        let failed = failed.unwrap();
        assert_eq!(status, 255);
        assert_eq!(failed["os"]["exit_code"], 17);
        assert_eq!(failed["home"]["status"], "skipped");
        let (split, status) = run(0);
        let split = split.unwrap();
        assert_eq!(status, 254);
        assert_eq!(split["os"]["status"], "switched");
        assert_eq!(split["home"]["state"], "aborted");
    }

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
