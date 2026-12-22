use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::{fs, io};

use serde::{Deserialize, Serialize};
use vug::nix_cache::{
    StorePath,
    signed::{Cache, Error as CacheError, Object},
};
use vug::starlark::Context;

use crate::declaration::{Backend, Profile};
use crate::environment::{E, Failure};
use crate::environment_lock::{Lock, Trust};

pub fn context() -> Result<(u32, Context), E> {
    let uid = unsafe { libc::getuid() };
    if uid != unsafe { libc::geteuid() } {
        return Err(Failure::invalid("real and effective UIDs must match"));
    }
    let mut host = [0; 257];
    if unsafe { libc::gethostname(host.as_mut_ptr(), 256) } != 0 {
        return Err(Failure::io(io::Error::last_os_error()));
    }
    let host_bytes = host.map(|c| c as u8);
    let host = std::ffi::CStr::from_bytes_until_nul(&host_bytes)
        .map_err(Failure::io)?
        .to_str()
        .map_err(Failure::io)?
        .to_ascii_lowercase();
    let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut result = std::ptr::null_mut();
    let mut storage = vec![0; 64 * 1024];
    if unsafe {
        libc::getpwuid_r(
            uid,
            pwd.as_mut_ptr(),
            storage.as_mut_ptr(),
            storage.len(),
            &mut result,
        )
    } != 0
        || result.is_null()
    {
        return Err(Failure::io("cannot resolve effective user's account"));
    }
    let user = unsafe { std::ffi::CStr::from_ptr((*result).pw_name) }
        .to_str()
        .map_err(Failure::io)?
        .to_owned();
    Ok((
        uid,
        Context {
            host,
            user,
            system: format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS),
        },
    ))
}

pub fn utc() -> String {
    let mut sec: libc::time_t = 0;
    let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
    unsafe {
        libc::time(&mut sec);
        libc::gmtime_r(&sec, tm.as_mut_ptr());
        let tm = tm.assume_init();
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
            1900 + tm.tm_year,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

pub fn require_linger(user: &str) -> Result<(), E> {
    let status = command(
        "loginctl",
        &["show-user", "--property=Linger", "--value", "--", user],
    )?;
    if status.trim() != "yes" {
        return Err(Failure::invalid("Linger=yes is required"));
    }
    Ok(())
}

pub fn systemctl(args: &[&str]) -> Result<String, E> {
    let mut all = vec!["--user", "--no-pager"];
    all.extend_from_slice(args);
    command("systemctl", &all)
}

pub fn command(program: &str, args: &[&str]) -> Result<String, E> {
    let result = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .map_err(Failure::io)?;
    if !result.status.success() {
        let stderr = String::from_utf8_lossy(&result.stderr);
        let tail = stderr.trim();
        let detail = if tail.is_empty() {
            String::new()
        } else {
            let max_bytes = 512;
            let start = tail.len().saturating_sub(max_bytes);
            let slice = &tail[tail.ceil_char_boundary(start)..];
            format!(": {slice}")
        };
        return Err(Failure::io(format!(
            "{program} returned {}{detail}",
            result.status
        )));
    }
    String::from_utf8(result.stdout).map_err(Failure::io)
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::PermissionsExt as _;
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
        return false;
    }
    let Ok(cpath) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(cpath.as_ptr(), libc::X_OK) == 0 }
}

fn resolve_bwrap_in_path(path: Option<&std::ffi::OsStr>) -> Result<PathBuf, E> {
    for dir in path.into_iter().flat_map(std::env::split_paths) {
        if !dir.is_absolute() {
            continue;
        }
        let candidate = dir.join("bwrap");
        if is_executable_file(&candidate) {
            return Ok(candidate);
        }
    }
    Err(Failure::io("bwrap not found on PATH"))
}

pub fn bwrap() -> Result<PathBuf, E> {
    if let Some(path) = option_env!("VUG_BWRAP") {
        return Ok(PathBuf::from(path));
    }
    if option_env!("VUG_BUNDLED_BWRAP").is_none() {
        static BWRAP: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        if let Some(path) = BWRAP.get() {
            return Ok(path.clone());
        }
        let resolved = resolve_bwrap_in_path(std::env::var_os("PATH").as_deref())?;
        let _ = BWRAP.set(resolved.clone());
        return Ok(resolved);
    }
    let path = std::env::current_exe()
        .map_err(Failure::io)?
        .with_file_name("vug-bwrap");
    if !path.is_file() {
        return Err(Failure::io(
            "the release archive's vug-bwrap must be next to vug",
        ));
    }
    Ok(path)
}

pub fn nix() -> &'static str {
    option_env!("VUG_NIX").unwrap_or("nix")
}

pub fn systemd_launch(
    operation: &str,
    executable: &Path,
    worker_args: &[&str],
    environment: &[(&str, &Path)],
) -> Result<(), E> {
    let mut request = Command::new("systemd-run");
    request.args([
        "--user",
        "--quiet",
        "--collect",
        "--service-type=exec",
        "--unit",
        &format!("vug-apply-{operation}.service"),
    ]);
    for (key, value) in environment {
        request.arg(format!("--setenv={key}={}", value.display()));
    }
    let status = request
        .arg("--")
        .arg(executable)
        .args(worker_args)
        .status()
        .map_err(Failure::io)?;
    if !status.success() {
        return Err(Failure::io(format!(
            "systemd worker launch failed: {status}"
        )));
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct UnitState {
    pub fields: BTreeMap<String, String>,
}

impl UnitState {
    pub fn fetch(name: &str) -> Result<Self, E> {
        let result = Command::new("systemctl").env("LC_ALL", "C").args(["--user", "--no-pager", "show", "--all",
            "--property=Id,Names,LoadState,UnitFileState,FragmentPath,SourcePath,DropInPaths,NeedDaemonReload,ActiveState,InvocationID,CanReload,Job,PartOf,ConsistsOf,BindsTo,BoundBy,Requires,RequiredBy,Wants,WantedBy,Conflicts,ConflictedBy,Triggers,TriggeredBy,PropagatesReloadTo,PropagatesStopTo",
            "--", name]).output().map_err(Failure::io)?;
        let fields = String::from_utf8(result.stdout)
            .map_err(Failure::io)?
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        let snapshot = Self { fields };
        if (!result.status.success() && snapshot.get("LoadState") != "not-found")
            || snapshot.get("LoadState").is_empty()
            || snapshot.get("ActiveState").is_empty()
        {
            return Err(Failure::io("systemd did not report unit state"));
        }
        Ok(snapshot)
    }
    pub fn get(&self, key: &str) -> &str {
        self.fields.get(key).map(String::as_str).unwrap_or("")
    }
    pub fn active(&self) -> Result<bool, E> {
        match self.get("ActiveState") {
            "active" => Ok(true),
            "inactive" | "failed" => Ok(false),
            _ => Err(Failure::invalid("unit activity is changing")),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "acquisition", rename_all = "snake_case", deny_unknown_fields)]
pub enum Acquisition {
    LocalPresent,
    Substitute,
    LocalBuild { drv_path: String },
    Blocked { reason: String },
}

fn present(store: &Path, path: &StorePath) -> Result<bool, E> {
    match fs::symlink_metadata(store.join(path.basename())) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Failure::io(e)),
    }
}

fn classify(
    local: bool,
    drv_path: Option<&str>,
    probe: impl FnOnce() -> Result<(), CacheError>,
) -> Acquisition {
    if local {
        return Acquisition::LocalPresent;
    }
    match probe() {
        Ok(()) => Acquisition::Substitute,
        Err(CacheError::Missing(_)) => match drv_path {
            Some(drv_path) => Acquisition::LocalBuild {
                drv_path: drv_path.into(),
            },
            None => Acquisition::Blocked {
                reason: "cache_missing".into(),
            },
        },
        Err(CacheError::Transport(_)) => Acquisition::Blocked {
            reason: "unavailable_unknown".into(),
        },
        Err(CacheError::Invalid(_)) => Acquisition::Blocked {
            reason: "invalid_cache_metadata".into(),
        },
    }
}

pub fn plan_acquisition(
    host: &crate::environment::Host,
    profile: &Profile,
    lock: &Lock,
    trust: &Trust,
    objects: &[Object],
) -> Result<BTreeMap<String, Acquisition>, E> {
    let cache = Cache::default();
    let daemon = profile.store_backend == Backend::NixDaemon;
    let store = if daemon {
        Path::new("/nix/store")
    } else {
        &host.store
    };
    let derivations = lock.derivations();
    let mut result = BTreeMap::new();
    for object in objects {
        let path = object.path.as_str();
        let entry = &lock.closure[path];
        let drv_path = derivations.get(path).copied().filter(|_| daemon);
        let acquisition = classify(present(store, &object.path)?, drv_path, || {
            if entry.local_build && daemon {
                return Err(CacheError::Missing(path.into()));
            }
            let origins = trust
                .origins(
                    &entry.substituter_hint,
                    &profile.id,
                    profile.store_backend,
                    host.uid,
                )
                .map_err(CacheError::Invalid)?;
            cache.available(object, &origins, trust.limits())
        });
        result.insert(path.into(), acquisition);
    }
    Ok(result)
}

pub fn pin_objects(
    host: &crate::environment::Host,
    checked: &crate::environment::Checked,
    acquisition: &BTreeMap<String, Acquisition>,
    roots: &Path,
    avoided_local_builds: &mut Vec<String>,
) -> Result<(), E> {
    let profile = &checked.declaration.profile;
    let trust = &checked.trust;
    let cache = Cache::default();
    let limits = trust.limits();
    let mut transfer_budget = limits.total_file_bytes;
    let urls = trust.daemon_urls(&profile.id).join(" ");
    let origins = |object: &Object| {
        let hint = &checked.lock.closure[object.path.as_str()].substituter_hint;
        trust
            .origins(hint, &profile.id, profile.store_backend, host.uid)
            .map_err(Failure::invalid)
    };
    let daemon = profile.store_backend == Backend::NixDaemon;
    let store = if daemon {
        Path::new("/nix/store")
    } else {
        &host.store
    };
    let verify_available = |object: &Object| {
        cache
            .available(object, &origins(object)?, limits)
            .map_err(cache_error)
    };
    let verify_archive = |object: &Object| {
        cache
            .archive_available(object, &origins(object)?, limits)
            .map_err(cache_error)
    };
    let plans_builds = acquisition
        .values()
        .any(|a| matches!(a, Acquisition::LocalBuild { .. }));
    // Check all expected substitutes before a build can make a missing substitute
    // appear locally. A cache disappearance still requires an explicit replan.
    for object in &checked.objects {
        if !present(store, &object.path)? {
            match acquisition[object.path.as_str()] {
                Acquisition::Substitute if plans_builds => verify_archive(object)?,
                Acquisition::Substitute => verify_available(object)?,
                Acquisition::LocalPresent => {
                    return Err(Failure::preconditions(format!(
                        "planned local store path disappeared: {}",
                        object.path
                    )));
                }
                _ => (),
            }
        }
    }
    let mut builds = None;
    let mut built = BTreeSet::new();
    for (i, object) in checked.objects.iter().enumerate() {
        let path = object.path.as_str();
        let pin = roots.join(i.to_string());
        if !daemon {
            if !object.local(store).map_err(Failure::invalid)? {
                cache
                    .realize(
                        object,
                        &origins(object)?,
                        store,
                        limits,
                        &mut transfer_budget,
                    )
                    .map_err(cache_error)?;
            }
            std::os::unix::fs::symlink(store.join(object.path.basename()), &pin)
                .map_err(Failure::io)?;
            continue;
        }
        let pin = pin
            .to_str()
            .ok_or_else(|| Failure::invalid("non-UTF-8 root path"))?;
        let planned = &acquisition[path];
        let local = present(store, &object.path)?;
        let try_substitute = || {
            verify_available(object)?;
            daemon_realise(path, &urls, Some(pin), false)
        };
        if !local {
            let avoided = acquire_missing(
                planned,
                try_substitute,
                |drv_path| {
                    if built.insert(drv_path.to_owned()) {
                        let dir = match &builds {
                            Some(dir) => dir,
                            None => builds.insert(
                                tempfile::tempdir_in(roots.parent().unwrap())
                                    .map_err(Failure::io)?,
                            ),
                        };
                        realise_derivation(
                            drv_path,
                            &urls,
                            &dir.path().join(built.len().to_string()),
                        )?;
                    }
                    if !present(store, &object.path)? {
                        return Err(Failure::invalid(format!(
                            "planned derivation did not produce {path}"
                        )));
                    }
                    if !daemon_realise(path, &urls, Some(pin), false)? {
                        return Err(Failure::transport(format!("daemon could not pin {path}")));
                    }
                    Ok(())
                },
                || verify_archive(object),
            )?;
            verify_pin(object, pin)?;
            if avoided {
                avoided_local_builds.push(path.to_owned());
            }
            continue;
        }
        if !daemon_realise(path, &urls, Some(pin), false)? {
            return Err(Failure::transport(format!("daemon could not pin {path}")));
        }
        verify_pin(object, pin)?;
    }
    Ok(())
}

/// Returns whether substitution avoided a planned build.
fn acquire_missing(
    plan: &Acquisition,
    substitute: impl FnOnce() -> Result<bool, E>,
    build: impl FnOnce(&str) -> Result<(), E>,
    archive: impl FnOnce() -> Result<(), E>,
) -> Result<bool, E> {
    match plan {
        Acquisition::Substitute => {
            if !substitute()? {
                archive()?;
                return Err(Failure::transport(
                    "daemon could not substitute planned store path",
                ));
            }
            Ok(false)
        }
        Acquisition::LocalBuild { drv_path } => {
            match substitute() {
                Ok(true) => return Ok(true),
                Ok(false) => (),
                Err(error) if matches!(error.code, "CACHE_MISSING" | "TRANSPORT_ERROR") => (),
                Err(error) => return Err(error),
            }
            build(drv_path)?;
            Ok(false)
        }
        Acquisition::LocalPresent => Err(Failure::preconditions(
            "planned local store path disappeared",
        )),
        Acquisition::Blocked { .. } => Err(Failure::invalid("plan has blocked store paths")),
    }
}

fn verify_pin(object: &Object, pin: &str) -> Result<(), E> {
    if fs::read_link(pin).map_err(Failure::io)? != Path::new(object.path.as_str()) {
        return Err(Failure::io("daemon root does not refer to locked path"));
    }
    daemon_verify(object)
}

fn daemon_realise(path: &str, urls: &str, pin: Option<&str>, build: bool) -> Result<bool, E> {
    let mut command = Command::new(option_env!("VUG_NIX_STORE").unwrap_or("nix-store"));
    command.args([
        "--store",
        "daemon",
        "--option",
        "max-jobs",
        if build { "1" } else { "0" },
        "--option",
        "builders",
        "",
        "--option",
        "fallback",
        if build { "true" } else { "false" },
        "--option",
        "substituters",
        urls,
        "--realise",
        path,
    ]);
    if let Some(pin) = pin {
        command.args(["--add-root", pin]);
    }
    let result = command
        .env("LC_ALL", "C")
        .stdout(Stdio::null())
        .status()
        .map_err(Failure::io)?;
    Ok(result.success())
}

pub fn realise_derivation(path: &str, urls: &str, root: &Path) -> Result<(), E> {
    crate::environment_lock::derivation_path(path).map_err(Failure::invalid)?;
    let root = root
        .to_str()
        .ok_or_else(|| Failure::invalid("non-UTF-8 build root path"))?;
    if !daemon_realise(path, urls, Some(root), true)? {
        return Err(Failure::io(format!("could not realise derivation {path}")));
    }
    Ok(())
}

fn cache_error(error: CacheError) -> E {
    match error {
        CacheError::Missing(path) => Failure::missing(path),
        CacheError::Transport(e) => Failure::transport(e),
        CacheError::Invalid(e) => Failure::invalid(e),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PathInfo {
    pub nar_hash: String,
    pub nar_size: u64,
    pub references: BTreeSet<String>,
    #[serde(default)]
    pub deriver: Option<String>,
}

pub fn daemon_deriver(path: &str) -> Option<String> {
    daemon_path_info(path)
        .ok()
        .and_then(|info| info.deriver)
        .filter(|drv| crate::environment_lock::derivation_path(drv).is_ok())
}

pub fn daemon_path_info(path: &str) -> Result<PathInfo, E> {
    let info = command(
        nix(),
        &[
            "--extra-experimental-features",
            "nix-command",
            "--store",
            "daemon",
            "path-info",
            "--json",
            path,
        ],
    )?;
    let mut info: BTreeMap<String, PathInfo> = serde_json::from_str(&info).map_err(Failure::io)?;
    let mut result = info
        .remove(path)
        .ok_or_else(|| Failure::io("Nix DB has no metadata for realized path"))?;
    result.nar_hash = vug::nix_cache::normalize_nar_hash(&result.nar_hash).map_err(Failure::io)?;
    Ok(result)
}

fn daemon_verify(object: &Object) -> Result<(), E> {
    let result = daemon_path_info(object.path.as_str())?;
    let refs = object
        .references
        .iter()
        .map(StorePath::as_str)
        .collect::<BTreeSet<_>>();
    if result.nar_hash != object.nar_hash
        || result.nar_size != object.nar_size
        || !refs
            .iter()
            .copied()
            .eq(result.references.iter().map(String::as_str))
    {
        return Err(Failure::invalid(format!(
            "Nix DB metadata differs from lock: {}",
            object.path
        )));
    }
    Ok(())
}

pub fn unix_exit(status: ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or_default())
}

pub fn xdg(name: &str, left: &Path, fallback: &str) -> Result<PathBuf, E> {
    let path = std::env::var_os(name)
        .map(PathBuf::from)
        .unwrap_or_else(|| left.join(fallback));
    if !path.is_absolute() || path.to_str().is_none_or(|s| s.contains(['\r', '\n', '\0'])) {
        return Err(Failure::invalid(format!(
            "{name} must be an absolute UTF-8 path"
        )));
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATH: &str = "/nix/store/11111111111111111111111111111111-fixture";
    const DRV: &str = "/nix/store/22222222222222222222222222222222-fixture.drv";

    #[test]
    fn plans_acquisition_and_never_probes_for_a_local_object() {
        assert_eq!(
            classify(true, None, || panic!("a local object never probes")),
            Acquisition::LocalPresent
        );
        assert_eq!(classify(false, None, || Ok(())), Acquisition::Substitute);
        assert_eq!(
            classify(false, Some(DRV), || Err(CacheError::Missing(PATH.into()))),
            Acquisition::LocalBuild {
                drv_path: DRV.into()
            }
        );
        assert_eq!(
            classify(false, None, || Err(CacheError::Missing(PATH.into()))),
            Acquisition::Blocked {
                reason: "cache_missing".into()
            }
        );
        assert_eq!(
            classify(false, Some(DRV), || Err(CacheError::Transport(
                "offline".into()
            ))),
            Acquisition::Blocked {
                reason: "unavailable_unknown".into()
            }
        );
    }

    #[test]
    fn a_disappearing_substitute_never_authorizes_a_build() {
        let missing = acquire_missing(
            &Acquisition::Substitute,
            || Err(Failure::missing(PATH.into())),
            |_| panic!("unexpected build"),
            || panic!("metadata already reported a 404"),
        )
        .unwrap_err();
        assert_eq!(missing.code, "CACHE_MISSING");
        let missing_archive = acquire_missing(
            &Acquisition::Substitute,
            || Ok(false),
            |_| panic!("unexpected build"),
            || Err(Failure::missing(PATH.into())),
        )
        .unwrap_err();
        assert_eq!(missing_archive.code, "CACHE_MISSING");
    }

    #[test]
    fn a_planned_build_is_attempted_only_after_substitution_fails() {
        let plan = Acquisition::LocalBuild {
            drv_path: DRV.into(),
        };
        let avoided = acquire_missing(
            &plan,
            || Ok(true),
            |_| panic!("substitution avoided a build"),
            || unreachable!(),
        )
        .unwrap();
        assert!(avoided);
        let mut built = vec![];
        let avoided = acquire_missing(
            &plan,
            || Err(Failure::missing(PATH.into())),
            |drv| {
                built.push(drv.to_owned());
                Ok(())
            },
            || unreachable!(),
        )
        .unwrap();
        assert!(!avoided);
        assert_eq!(built, [DRV]);
    }

    #[test]
    fn bwrap_resolves_to_an_absolute_executable_and_ignores_generation_bin_shadowing() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let non_exec = dir.path().join("non-exec");
        let exec_dir = dir.path().join("real-bin");
        let gen_bin = dir.path().join("gen-bin");
        for d in [&non_exec, &exec_dir, &gen_bin] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(non_exec.join("bwrap"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(non_exec.join("bwrap"), fs::Permissions::from_mode(0o644)).unwrap();

        let real_bwrap = exec_dir.join("bwrap");
        fs::write(&real_bwrap, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&real_bwrap, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(resolve_bwrap_in_path(None).is_err());
        assert!(resolve_bwrap_in_path(Some(std::ffi::OsStr::new("relative/bin"))).is_err());
        let search = std::env::join_paths([
            PathBuf::from("relative/bin"),
            non_exec.clone(),
            exec_dir.clone(),
        ])
        .unwrap();
        let resolved = resolve_bwrap_in_path(Some(&search)).unwrap();
        assert!(resolved.is_absolute());
        assert_eq!(resolved, real_bwrap);

        let sentinel = dir.path().join("hijacked");
        let fake_bwrap = gen_bin.join("bwrap");
        fs::write(
            &fake_bwrap,
            format!("#!/bin/sh\ntouch \"{}\"\nexit 99\n", sentinel.display()),
        )
        .unwrap();
        fs::set_permissions(&fake_bwrap, fs::Permissions::from_mode(0o755)).unwrap();

        let host_bwrap = bwrap().unwrap();
        assert!(host_bwrap.is_absolute(), "{host_bwrap:?}");
        let child_path = std::env::join_paths([gen_bin, exec_dir]).unwrap();
        let status = Command::new(&host_bwrap)
            .arg("--version")
            .env("PATH", child_path)
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
        assert!(!sentinel.exists());
    }
}
