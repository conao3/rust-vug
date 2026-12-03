use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::{fs, io};

use serde::Deserialize;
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
    let mut host = [0; 256];
    if unsafe { libc::gethostname(host.as_mut_ptr(), host.len()) } != 0 {
        return Err(Failure::io(io::Error::last_os_error()));
    }
    let host = unsafe { std::ffi::CStr::from_ptr(host.as_ptr()) }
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
        return Err(Failure::io(format!("{program} returned {}", result.status)));
    }
    String::from_utf8(result.stdout).map_err(Failure::io)
}

pub fn bwrap() -> Result<PathBuf, E> {
    if let Some(path) = option_env!("VUG_BWRAP") {
        return Ok(PathBuf::from(path));
    }
    if option_env!("VUG_BUNDLED_BWRAP").is_none() {
        return Ok(PathBuf::from("bwrap"));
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
    pub fn related(&self, name: &str) -> BTreeSet<String> {
        [
            "Names",
            "PartOf",
            "ConsistsOf",
            "BindsTo",
            "BoundBy",
            "Requires",
            "RequiredBy",
            "Wants",
            "WantedBy",
            "Conflicts",
            "ConflictedBy",
            "Triggers",
            "TriggeredBy",
            "PropagatesReloadTo",
            "PropagatesStopTo",
        ]
        .iter()
        .flat_map(|field| self.get(field).split_ascii_whitespace())
        .filter(|n| *n != name)
        .map(str::to_owned)
        .collect()
    }
}

pub fn pin_objects(
    profile: &Profile,
    lock: &Lock,
    trust: &Trust,
    uid: u32,
    objects: &[Object],
    store: &Path,
    roots: &Path,
) -> Result<(), E> {
    let cache = Cache::default();
    let limits = trust.limits();
    let mut transfer_budget = limits.total_file_bytes;
    let urls = trust.daemon_urls(&profile.id).join(" ");
    for (i, object) in objects.iter().enumerate() {
        let hint = &lock.closure[object.path.as_str()].substituter_hint;
        let origins = trust
            .origins(hint, &profile.id, profile.store_backend, uid)
            .map_err(Failure::invalid)?;
        let pin = roots.join(i.to_string());
        match profile.store_backend {
            Backend::VugOwned => {
                cache
                    .realize(object, &origins, store, limits, &mut transfer_budget)
                    .map_err(cache_error)?;
                std::os::unix::fs::symlink(store.join(object.path.basename()), &pin)
                    .map_err(Failure::io)?;
            }
            Backend::NixDaemon => {
                if !Path::new(object.path.as_str()).exists() {
                    cache
                        .available(object, &origins, limits)
                        .map_err(cache_error)?;
                }
                let pin = pin
                    .to_str()
                    .ok_or_else(|| Failure::invalid("non-UTF-8 root path"))?;
                let result = Command::new(option_env!("VUG_NIX_STORE").unwrap_or("nix-store"))
                    .args([
                        "--store",
                        "daemon",
                        "--option",
                        "max-jobs",
                        "0",
                        "--option",
                        "builders",
                        "",
                        "--option",
                        "fallback",
                        "false",
                        "--option",
                        "substituters",
                        &urls,
                        "--realise",
                        object.path.as_str(),
                        "--add-root",
                        pin,
                    ])
                    .env("LC_ALL", "C")
                    .output()
                    .map_err(Failure::io)?;
                if !result.status.success() {
                    cache
                        .available(object, &origins, limits)
                        .map_err(cache_error)?;
                    return Err(Failure::transport(format!(
                        "daemon did not realize {}",
                        object.path
                    )));
                }
                if fs::read_link(pin).map_err(Failure::io)? != Path::new(object.path.as_str()) {
                    return Err(Failure::io("daemon root does not refer to locked path"));
                }
                daemon_verify(object)?;
            }
        }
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
struct PathInfo {
    nar_hash: String,
    nar_size: u64,
    references: BTreeSet<String>,
}

fn daemon_verify(object: &Object) -> Result<(), E> {
    let info = command(
        nix(),
        &[
            "--extra-experimental-features",
            "nix-command",
            "--store",
            "daemon",
            "path-info",
            "--json",
            object.path.as_str(),
        ],
    )?;
    let info: BTreeMap<String, PathInfo> = serde_json::from_str(&info).map_err(Failure::io)?;
    let result = info
        .get(object.path.as_str())
        .ok_or_else(|| Failure::io("Nix DB has no metadata for realized path"))?;
    let normalized = normalize_nar_hash(&result.nar_hash)?;
    let refs = object
        .references
        .iter()
        .map(StorePath::as_str)
        .collect::<BTreeSet<_>>();
    if normalized != object.nar_hash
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

fn normalize_nar_hash(hash: &str) -> Result<String, E> {
    if vug::nix_cache::parse_hash(hash).is_ok() {
        return Ok(hash.to_owned());
    }
    let normalized = command(
        "nix",
        &[
            "--extra-experimental-features",
            "nix-command",
            "hash",
            "convert",
            "--to",
            "nix32",
            hash,
        ],
    )?;
    let normalized = normalized.trim();
    let normalized = if normalized.starts_with("sha256:") {
        normalized.to_owned()
    } else {
        format!("sha256:{normalized}")
    };
    vug::nix_cache::parse_hash(&normalized).map_err(Failure::io)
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
