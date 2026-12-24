//! Absolute paths of the host programs vug runs.
//!
//! A program resolves to the path fixed at build time where the package sets
//! one, and otherwise to the first executable in an absolute `PATH` entry. Each
//! name resolves once per process.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::{E, Failure};

/// The programs of the running NixOS generation, for observing that system
/// itself independently of the caller's `PATH`.
pub const SYSTEM_NIX_STORE: &str = "/run/current-system/sw/bin/nix-store";
pub const SYSTEM_SYSTEMCTL: &str = "/run/current-system/sw/bin/systemctl";

const NIXOS_SUDO: &str = "/run/wrappers/bin/sudo";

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

fn search(name: &str, path: Option<&OsStr>) -> Result<PathBuf, E> {
    path.into_iter()
        .flat_map(std::env::split_paths)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable_file(candidate))
        .ok_or_else(|| Failure::io(format!("{name} not found on PATH")))
}

fn program(name: &'static str) -> Result<PathBuf, E> {
    static RESOLVED: Mutex<BTreeMap<&str, PathBuf>> = Mutex::new(BTreeMap::new());
    let mut resolved = RESOLVED.lock().map_err(Failure::io)?;
    if let Some(path) = resolved.get(name) {
        return Ok(path.clone());
    }
    let path = search(name, std::env::var_os("PATH").as_deref())?;
    resolved.insert(name, path.clone());
    Ok(path)
}

fn fixed_or(fixed: Option<&str>, name: &'static str) -> Result<PathBuf, E> {
    fixed.map_or_else(|| program(name), |path| Ok(path.into()))
}

pub fn systemctl() -> Result<PathBuf, E> {
    program("systemctl")
}

pub fn systemd_run() -> Result<PathBuf, E> {
    program("systemd-run")
}

pub fn loginctl() -> Result<PathBuf, E> {
    program("loginctl")
}

/// The NixOS setuid wrapper, or `sudo` from `PATH` on another system.
pub fn sudo() -> Result<PathBuf, E> {
    let wrapper = Path::new(NIXOS_SUDO);
    if is_executable_file(wrapper) {
        return Ok(wrapper.to_owned());
    }
    program("sudo")
}

pub fn nix() -> Result<PathBuf, E> {
    fixed_or(option_env!("VUG_NIX"), "nix")
}

pub fn nix_store() -> Result<PathBuf, E> {
    fixed_or(option_env!("VUG_NIX_STORE"), "nix-store")
}

pub fn bwrap() -> Result<PathBuf, E> {
    if option_env!("VUG_BWRAP").is_some() || option_env!("VUG_BUNDLED_BWRAP").is_none() {
        return fixed_or(option_env!("VUG_BWRAP"), "bwrap");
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

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};

    use super::*;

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

        assert!(search("bwrap", None).is_err());
        assert!(search("bwrap", Some(std::ffi::OsStr::new("relative/bin"))).is_err());
        let path = std::env::join_paths([
            PathBuf::from("relative/bin"),
            non_exec.clone(),
            exec_dir.clone(),
        ])
        .unwrap();
        let resolved = search("bwrap", Some(&path)).unwrap();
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
