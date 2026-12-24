//! Command-scoped FHS: a bubblewrap namespace with the lock-fixed `/usr`
//! mappings and only the host resources a command's `bind` names.

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::{DirBuilderExt as _, FileTypeExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::environment::{E, Failure, Host};

const ETC: &[&str] = &[
    "/etc/passwd",
    "/etc/group",
    "/etc/hosts",
    "/etc/resolv.conf",
    "/etc/nsswitch.conf",
    "/etc/localtime",
    "/etc/machine-id",
    "/etc/ssl/certs",
    "/etc/pki",
    "/etc/fonts",
];

const PASSED: &[&str] = &[
    "TERM",
    "COLORTERM",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    "USER",
    "LOGNAME",
];

pub struct Sandbox<'a> {
    /// Host source and in-namespace path of each read-only store bind.
    pub store: Vec<(PathBuf, PathBuf)>,
    /// Host source and `usr/...` destination of each locked FHS mapping.
    pub mappings: Vec<(PathBuf, String)>,
    /// Host path and store path of each locked closure entry a mapping may resolve into.
    pub roots: Vec<(PathBuf, PathBuf)>,
    /// Additional read-only binds at their own paths (generation, local executable).
    pub extra: Vec<PathBuf>,
    pub binds: &'a [String],
    pub project: PathBuf,
    pub home: PathBuf,
    pub uid: u32,
    pub path: OsString,
    /// Host paths a project binding must not expose.
    pub protected: Vec<PathBuf>,
}

/// The trust policy, generations, private store and user units of `host`.
pub fn protected_paths(host: &Host) -> Vec<PathBuf> {
    vec![
        host.trust.clone(),
        host.state.clone(),
        host.store.clone(),
        host.config.join("systemd"),
        host.home.join(".config/systemd"),
    ]
}

/// The paths `path` names: its canonical form, and the canonical form of its
/// directory with its own name kept, which differ when `path` is a symlink.
/// Components that do not exist yet are kept as they are.
fn locations(path: &Path) -> [PathBuf; 2] {
    fn existing(path: &Path) -> PathBuf {
        path.canonicalize()
            .unwrap_or_else(|_| match (path.parent(), path.file_name()) {
                (Some(parent), Some(name)) => existing(parent).join(name),
                _ => path.to_owned(),
            })
    }
    let named = match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => existing(parent).join(name),
        _ => path.to_owned(),
    };
    [existing(path), named]
}

/// Refuses a project directory that holds Home, or that overlaps vug's own
/// state, the user units or the runtime directory.
fn check_project(
    sandbox: &Sandbox,
    bind: &str,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> Result<(), E> {
    let [project, _] = locations(&sandbox.project);
    if project == Path::new("/")
        || sandbox.home.starts_with(&project)
        || locations(&sandbox.home)
            .iter()
            .any(|home| home.starts_with(&project))
    {
        return Err(Failure::invalid(format!(
            "{bind} must not expose / or the whole home directory"
        )));
    }
    let runtime = env("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| Path::new("/run/user").join(sandbox.uid.to_string()));
    for protected in sandbox.protected.iter().chain([&runtime]) {
        if locations(protected)
            .iter()
            .any(|p| p.starts_with(&project) || project.starts_with(p))
        {
            return Err(Failure::invalid(format!(
                "{bind} must not expose {}",
                protected.display()
            )));
        }
    }
    Ok(())
}

/// Resolves symlinks in `source` the way the namespace would see them and
/// fails if any step leaves the locked output in `roots` that holds `source`.
fn resolve(source: &Path, roots: &[(PathBuf, PathBuf)]) -> Result<PathBuf, String> {
    use std::path::Component;
    let (root, own) = roots
        .iter()
        .find(|(actual, _)| source.starts_with(actual))
        .ok_or("source is outside the locked store paths")?;
    let metadata = fs::symlink_metadata(root).map_err(|e| format!("{}: {e}", root.display()))?;
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "the locked output {} is itself a symlink",
            own.display()
        ));
    }
    let mut current = root.clone();
    let mut pending: Vec<OsString> = source
        .strip_prefix(root)
        .unwrap()
        .components()
        .rev()
        .map(|c| c.as_os_str().to_owned())
        .collect();
    let mut hops = 0;
    while let Some(part) = pending.pop() {
        match Path::new(&part).components().next() {
            Some(Component::CurDir) | None => continue,
            Some(Component::ParentDir) => {
                if current == *root {
                    return Err("symlink escapes its store path".into());
                }
                current.pop();
                continue;
            }
            _ => {}
        }
        let next = current.join(&part);
        let metadata =
            fs::symlink_metadata(&next).map_err(|e| format!("{}: {e}", next.display()))?;
        if !metadata.file_type().is_symlink() {
            current = next;
            continue;
        }
        hops += 1;
        if hops > 40 {
            return Err("too many symlinks".into());
        }
        let target = fs::read_link(&next).map_err(|e| e.to_string())?;
        let rest = if target.is_absolute() {
            let inside = target.strip_prefix(own).map_err(|_| {
                format!(
                    "symlink to {} leaves the locked output {}",
                    target.display(),
                    own.display()
                )
            })?;
            current = root.clone();
            inside.to_owned()
        } else {
            target
        };
        pending.extend(rest.components().rev().map(|c| c.as_os_str().to_owned()));
    }
    let real = fs::canonicalize(&current).map_err(|e| format!("{}: {e}", current.display()))?;
    let real_root = fs::canonicalize(root).map_err(|e| format!("{}: {e}", root.display()))?;
    if !real.starts_with(&real_root) {
        return Err(format!(
            "{} resolves outside the locked output {}",
            source.display(),
            own.display()
        ));
    }
    Ok(real)
}

/// The bubblewrap invocation up to (not including) `--` and the program.
pub fn command(
    bwrap: &Path,
    sandbox: &Sandbox,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> Result<Command, E> {
    let mut args: Vec<OsString> = Vec::new();
    let mut push = |values: &[&dyn AsRef<std::ffi::OsStr>]| {
        args.extend(values.iter().map(|v| v.as_ref().to_owned()));
    };
    push(&[&"--unshare-user", &"--unshare-pid", &"--unshare-ipc"]);
    if !sandbox.binds.iter().any(|bind| bind == "network") {
        push(&[&"--unshare-net"]);
    }
    push(&[
        &"--new-session",
        &"--die-with-parent",
        &"--clearenv",
        &"--proc",
        &"/proc",
        &"--dev",
        &"/dev",
        &"--tmpfs",
        &"/dev/shm",
        &"--tmpfs",
        &"/tmp",
        &"--dir",
        &sandbox.home,
    ]);
    // The project comes first, so no project file can cover a locked path, a
    // generation or a socket bound after it.
    let mut chdir = sandbox.home.clone();
    for (bind, kind) in [("project-ro", "--ro-bind"), ("project-rw", "--bind")] {
        if sandbox.binds.iter().any(|b| b == bind) {
            check_project(sandbox, bind, env)?;
            push(&[&kind, &sandbox.project, &sandbox.project]);
            chdir = sandbox.project.clone();
        }
    }
    for (source, target) in &sandbox.store {
        // A store object that is a symlink is recreated as one, so its target
        // resolves inside the sandbox instead of being followed by bubblewrap.
        match fs::symlink_metadata(source) {
            Ok(m) if m.file_type().is_symlink() => {
                let link = fs::read_link(source).map_err(Failure::io)?;
                push(&[&"--symlink", &link, target]);
            }
            _ => push(&[&"--ro-bind", source, target]),
        }
    }
    for (source, to) in &sandbox.mappings {
        if fs::symlink_metadata(source).is_err() {
            return Err(Failure::preconditions(format!(
                "FHS mapping source for {to} is missing"
            )));
        }
        let resolved = resolve(source, &sandbox.roots)
            .map_err(|e| Failure::preconditions(format!("FHS mapping for {to}: {e}")))?;
        push(&[&"--ro-bind", &resolved, &Path::new("/").join(to)]);
    }
    for (link, target) in [
        ("/lib64", "usr/lib64"),
        ("/lib", "usr/lib"),
        ("/bin", "usr/bin"),
        ("/sbin", "usr/sbin"),
    ] {
        push(&[&"--symlink", &target, &link]);
    }
    for path in ETC {
        push(&[&"--ro-bind-try", path, path]);
    }
    for path in &sandbox.extra {
        push(&[&"--ro-bind", path, path]);
    }
    let mut vars: Vec<(String, OsString)> = PASSED
        .iter()
        .filter_map(|k| env(k).map(|v| ((*k).to_owned(), v)))
        .collect();
    vars.push(("HOME".into(), sandbox.home.clone().into_os_string()));
    vars.push(("PATH".into(), sandbox.path.clone()));
    for bind in sandbox.binds {
        match bind.as_str() {
            // Bound before the locked paths.
            "project-ro" | "project-rw" => (),
            // Read when the namespaces are unshared.
            "network" => (),
            "x11" => {
                let display = env("DISPLAY")
                    .and_then(|d| d.into_string().ok())
                    .ok_or_else(|| Failure::preconditions("x11 binding requires DISPLAY"))?;
                let number = display
                    .strip_prefix(':')
                    .map(|d| d.split('.').next().unwrap_or_default())
                    .filter(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
                    .ok_or_else(|| {
                        Failure::preconditions("x11 binding requires a local DISPLAY")
                    })?;
                let target = PathBuf::from(format!("/tmp/.X11-unix/X{number}"));
                let socket = check_socket(&target, None, "X11")?;
                // Bind the canonical host socket at the X11 path DISPLAY expects inside /tmp.
                push(&[&"--ro-bind", &socket, &target]);
                vars.push(("DISPLAY".into(), display.clone().into()));
                if let Some(auth) = env("XAUTHORITY").map(PathBuf::from) {
                    owned(&auth, sandbox.uid, false, "XAUTHORITY")?;
                    push(&[&"--ro-bind", &auth, &auth]);
                    vars.push(("XAUTHORITY".into(), auth.into_os_string()));
                }
            }
            "wayland" => {
                let runtime = runtime_dir(env)?;
                let name = env("WAYLAND_DISPLAY").unwrap_or_else(|| "wayland-0".into());
                if !valid_wayland_name(&name) {
                    return Err(Failure::preconditions(
                        "wayland binding requires a socket name in XDG_RUNTIME_DIR",
                    ));
                }
                let socket = runtime.join(name);
                check_socket(&socket, Some(sandbox.uid), "Wayland")?;
                push(&[&"--ro-bind", &socket, &socket]);
                vars.push(("WAYLAND_DISPLAY".into(), socket.into_os_string()));
                vars.push(("XDG_RUNTIME_DIR".into(), runtime.into_os_string()));
            }
            "dbus" => {
                let socket = match env("DBUS_SESSION_BUS_ADDRESS")
                    .and_then(|a| a.into_string().ok())
                {
                    Some(address) => address
                        .split(';')
                        .next()
                        .and_then(|a| a.strip_prefix("unix:"))
                        .and_then(|a| a.split(',').find_map(|kv| kv.strip_prefix("path=")))
                        .map(PathBuf::from)
                        .ok_or_else(|| {
                            Failure::preconditions("dbus binding requires a unix:path= bus address")
                        })?,
                    None => runtime_dir(env)?.join("bus"),
                };
                check_socket(&socket, Some(sandbox.uid), "D-Bus")?;
                push(&[&"--ro-bind", &socket, &socket]);
                let mut address = OsString::from("unix:path=");
                address.push(&socket);
                vars.push(("DBUS_SESSION_BUS_ADDRESS".into(), address));
            }
            "gpu" => {
                let mut nodes = fs::read_dir("/dev/dri")
                    .map_err(|_| Failure::preconditions("gpu binding requires /dev/dri"))?
                    .filter_map(Result::ok)
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with("renderD"))
                    })
                    .collect::<Vec<_>>();
                nodes.sort();
                if nodes.is_empty() {
                    return Err(Failure::preconditions("gpu binding found no render node"));
                }
                for node in &nodes {
                    push(&[&"--dev-bind", node, node]);
                }
                push(&[
                    &"--ro-bind-try",
                    &"/run/opengl-driver",
                    &"/run/opengl-driver",
                ]);
            }
            "tmux" => {
                let value = env("TMUX")
                    .and_then(|v| v.into_string().ok())
                    .ok_or_else(|| Failure::preconditions("tmux binding requires TMUX"))?;
                let socket = PathBuf::from(value.split(',').next().unwrap_or_default());
                check_socket(&socket, Some(sandbox.uid), "tmux")?;
                push(&[&"--ro-bind", &socket, &socket]);
                vars.push(("TMUX".into(), value.into()));
            }
            "ssh-agent" => {
                let socket = env("SSH_AUTH_SOCK").map(PathBuf::from).ok_or_else(|| {
                    Failure::preconditions("ssh-agent binding requires SSH_AUTH_SOCK")
                })?;
                check_socket(&socket, Some(sandbox.uid), "SSH agent")?;
                push(&[&"--ro-bind", &socket, &socket]);
                vars.push(("SSH_AUTH_SOCK".into(), socket.into_os_string()));
            }
            "docker" => {
                let socket = match env("DOCKER_HOST").and_then(|v| v.into_string().ok()) {
                    Some(host) => {
                        host.strip_prefix("unix://")
                            .map(PathBuf::from)
                            .ok_or_else(|| {
                                Failure::preconditions(
                                    "docker binding requires a unix:// DOCKER_HOST",
                                )
                            })?
                    }
                    None => PathBuf::from("/run/docker.sock"),
                };
                let socket = check_socket(&socket, None, "Docker")?;
                push(&[&"--ro-bind", &socket, &socket]);
                let mut host = OsString::from("unix://");
                host.push(&socket);
                vars.push(("DOCKER_HOST".into(), host));
            }
            "nix-daemon" => {
                let socket = check_socket(
                    Path::new("/nix/var/nix/daemon-socket/socket"),
                    None,
                    "Nix daemon",
                )?;
                push(&[&"--ro-bind", &socket, &socket]);
                vars.push(("NIX_REMOTE".into(), "daemon".into()));
            }
            "host-tmp" => {
                let dir = env("TMPDIR")
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .unwrap_or_else(|| PathBuf::from("/tmp"))
                    .join(format!("vug-{}", sandbox.uid));
                match fs::DirBuilder::new().mode(0o700).create(&dir) {
                    Ok(()) => (),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
                    Err(e) => return Err(Failure::io(e)),
                }
                owned(&dir, sandbox.uid, true, "host-tmp directory")?;
                push(&[&"--bind", &dir, &dir]);
                vars.push(("VUG_HOST_TMP".into(), dir.into_os_string()));
            }
            other => {
                return Err(Failure::invalid(format!("unknown FHS binding {other}")));
            }
        }
    }
    for (name, value) in &vars {
        push(&[&"--setenv", name, value]);
    }
    push(&[&"--chdir", &chdir]);
    let mut command = Command::new(bwrap);
    command.args(args);
    Ok(command)
}

fn valid_wayland_name(name: &std::ffi::OsStr) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::Component;
    if name.as_bytes().contains(&b'/') {
        return false;
    }
    let mut components = Path::new(name).components();
    matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(_)), None)
    )
}

fn runtime_dir(env: &dyn Fn(&str) -> Option<OsString>) -> Result<PathBuf, E> {
    env("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| Failure::preconditions("binding requires XDG_RUNTIME_DIR"))
}

/// A user-scoped socket must be the user's own and not a symlink; a system
/// socket (`uid` none) is resolved and only has to be a socket.
fn check_socket(path: &Path, uid: Option<u32>, what: &str) -> Result<PathBuf, E> {
    let unavailable = || Failure::preconditions(format!("{what} socket is unavailable"));
    if !path.is_absolute() {
        return Err(unavailable());
    }
    let path = match uid {
        Some(_) => path.to_owned(),
        None => path.canonicalize().map_err(|_| unavailable())?,
    };
    let meta = fs::symlink_metadata(&path).map_err(|_| unavailable())?;
    if !meta.file_type().is_socket() || uid.is_some_and(|u| meta.uid() != u) {
        return Err(Failure::preconditions(format!(
            "{what} socket has the wrong type or owner"
        )));
    }
    Ok(path)
}

fn owned(path: &Path, uid: u32, dir: bool, what: &str) -> Result<(), E> {
    let meta = fs::symlink_metadata(path)
        .map_err(|_| Failure::preconditions(format!("{what} is unavailable")))?;
    let kind = if dir { meta.is_dir() } else { meta.is_file() };
    if !path.is_absolute() || !kind || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(Failure::preconditions(format!(
            "{what} must be private to the user"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn read<const N: usize>(bytes: &[u8], at: usize) -> u64 {
        let mut buf = [0; 8];
        buf[..N].copy_from_slice(&bytes[at..at + N]);
        u64::from_le_bytes(buf)
    }

    fn cstr(bytes: &[u8], at: usize) -> String {
        let end = bytes[at..].iter().position(|b| *b == 0).unwrap();
        String::from_utf8(bytes[at..at + end].to_vec()).unwrap()
    }

    fn overwrite(bytes: &mut [u8], at: usize, value: &str) {
        let old = cstr(bytes, at).len();
        assert!(value.len() <= old);
        bytes[at..at + old].fill(0);
        bytes[at..at + value.len()].copy_from_slice(value.as_bytes());
    }

    /// Rewrite a Nix-built ELF to the FHS loader and `/usr/lib`, returning
    /// the original loader path and the directories it searched.
    fn to_fhs(bytes: &mut [u8]) -> (Option<String>, Vec<String>, Vec<String>) {
        let phoff = read::<8>(bytes, 0x20) as usize;
        let phentsize = read::<2>(bytes, 0x36) as usize;
        let phnum = read::<2>(bytes, 0x38) as usize;
        let headers: Vec<(u64, u64, u64, u64)> = (0..phnum)
            .map(|i| {
                let h = phoff + i * phentsize;
                (
                    read::<4>(bytes, h),
                    read::<8>(bytes, h + 8),
                    read::<8>(bytes, h + 16),
                    read::<8>(bytes, h + 32),
                )
            })
            .collect();
        let offset = |vaddr: u64| {
            headers
                .iter()
                .find(|(t, _, v, size)| *t == 1 && (*v..v + size).contains(&vaddr))
                .map(|(_, off, v, _)| (vaddr - v + off) as usize)
                .unwrap()
        };
        let interp = headers.iter().find(|h| h.0 == 3).map(|h| {
            let at = h.1 as usize;
            let interp = cstr(bytes, at);
            overwrite(bytes, at, "/lib64/ld-linux-x86-64.so.2");
            interp
        });
        let dynamic = headers.iter().find(|h| h.0 == 2).unwrap();
        let entries: Vec<(u64, u64)> = (0..dynamic.3 as usize / 16)
            .map(|i| {
                let at = dynamic.1 as usize + i * 16;
                (read::<8>(bytes, at), read::<8>(bytes, at + 8))
            })
            .take_while(|(tag, _)| *tag != 0)
            .collect();
        let strtab = offset(entries.iter().find(|e| e.0 == 5).unwrap().1);
        let needed = entries
            .iter()
            .filter(|e| e.0 == 1)
            .map(|e| cstr(bytes, strtab + e.1 as usize))
            .collect();
        let mut dirs = Vec::new();
        for (_, value) in entries.iter().filter(|e| e.0 == 15 || e.0 == 29) {
            let at = strtab + *value as usize;
            dirs.extend(cstr(bytes, at).split(':').map(str::to_owned));
            overwrite(bytes, at, "/usr/lib");
        }
        (interp, dirs, needed)
    }

    fn sandbox<'a>(
        store: &Path,
        mappings: &[(String, String)],
        binds: &'a [String],
    ) -> Sandbox<'a> {
        Sandbox {
            store: vec![],
            mappings: mappings
                .iter()
                .map(|(from, to)| (store.join(from), to.clone()))
                .collect(),
            roots: vec![(store.to_owned(), store.to_owned())],
            extra: vec![],
            binds,
            project: store.to_owned(),
            home: PathBuf::from("/home/vug-test"),
            uid: unsafe { libc::getuid() },
            path: "/usr/bin".into(),
            protected: vec![],
        }
    }

    fn bwrap_usable() -> bool {
        Command::new(crate::environment::tools::bwrap().unwrap())
            .args(["--unshare-user", "--ro-bind", "/", "/", "true"])
            .status()
            .is_ok_and(|s| s.success())
    }

    /// A store directory holding a Nix-built `true` and its libraries
    /// rewritten to load only from the FHS loader and `/usr/lib`, and the
    /// mappings that place them there.
    fn fhs_true() -> Option<(tempfile::TempDir, Vec<(String, String)>)> {
        let path = std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|d| d.join("true"))
            .find_map(|p| {
                p.canonicalize()
                    .ok()
                    .filter(|p| p.starts_with("/nix/store"))
            })?;
        let mut bytes = fs::read(path).ok()?;
        let (interp, mut dirs, mut pending) = to_fhs(&mut bytes);
        let store = tempfile::tempdir().unwrap();
        fs::create_dir(store.path().join("lib")).unwrap();
        let write = |name: &str, bytes: &[u8]| {
            let path = store.path().join(name);
            fs::write(&path, bytes).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o555)).unwrap();
        };
        write("true", &bytes);
        write("ld.so", &fs::read(interp?).ok()?);
        let mut mappings = vec![
            (
                "ld.so".to_owned(),
                "usr/lib64/ld-linux-x86-64.so.2".to_owned(),
            ),
            ("true".to_owned(), "usr/bin/true".to_owned()),
        ];
        let mut done = BTreeSet::from(["ld-linux-x86-64.so.2".to_owned()]);
        while let Some(name) = pending.pop() {
            if !done.insert(name.clone()) {
                continue;
            }
            let source = dirs
                .iter()
                .map(|d| Path::new(d).join(&name))
                .find(|p| p.is_file())?;
            let mut bytes = fs::read(source).ok()?;
            let (_, more_dirs, needed) = to_fhs(&mut bytes);
            dirs.extend(more_dirs);
            pending.extend(needed);
            write(&format!("lib/{name}"), &bytes);
            mappings.push((format!("lib/{name}"), format!("usr/lib/{name}")));
        }
        Some((store, mappings))
    }

    fn run_true(store: &Path, mappings: &[(String, String)]) -> std::process::ExitStatus {
        let sandbox = sandbox(store, mappings, &[]);
        let mut command = command(
            &crate::environment::tools::bwrap().unwrap(),
            &sandbox,
            &|_| None,
        )
        .unwrap();
        command.args(["--", "/usr/bin/true"]).status().unwrap()
    }

    #[test]
    fn x86_64_elf_runs_from_the_mapped_loader_and_libraries() {
        if !bwrap_usable() {
            eprintln!("skipping: bubblewrap cannot create a user namespace here");
            return;
        }
        let Some((store, mappings)) = fhs_true() else {
            eprintln!("skipping: no Nix-built true on PATH");
            return;
        };
        assert!(run_true(store.path(), &mappings).success());
        let without_libc: Vec<_> = mappings
            .iter()
            .filter(|(_, to)| to != "usr/lib/libc.so.6")
            .cloned()
            .collect();
        assert!(!run_true(store.path(), &without_libc).success());
        let without_loader: Vec<_> = mappings
            .iter()
            .filter(|(_, to)| !to.starts_with("usr/lib64"))
            .cloned()
            .collect();
        assert!(!run_true(store.path(), &without_loader).success());
    }

    #[test]
    fn conflicting_destinations_and_missing_loader_are_rejected() {
        let declaration = |mappings: serde_json::Value| {
            crate::declaration::Declaration::parse(serde_json::json!({
                "schema_version": 1,
                "profile": {"id": "p", "kind": "home", "host": "h", "user": "u",
                            "system": "x86_64-linux", "store_backend": "vug-owned"},
                "nixpkgs": {"rev": "0123456789abcdef0123456789abcdef01234567",
                            "allow_unfree": false, "permitted_insecure": []},
                "packages": {"glibc": {"attr": ["glibc"], "outputs": ["out"]}},
                "fhs_profiles": {"base": {"runtime_x86_64": mappings}},
            }))
        };
        let map = |from: &str, to: &str| serde_json::json!({"package": "glibc", "output": "out", "from": from, "to": to});
        let loader = map("lib/ld-linux-x86-64.so.2", "usr/lib64/ld-linux-x86-64.so.2");
        assert!(declaration(serde_json::json!([loader, map("lib", "usr/lib")])).is_ok());
        for conflict in [
            "usr/lib64/ld-linux-x86-64.so.2",
            "usr/lib64",
            "usr/lib64/ld-linux-x86-64.so.2/x",
        ] {
            let error = declaration(serde_json::json!([loader, map("lib", conflict)])).unwrap_err();
            assert!(error.contains("conflicting FHS mapping"), "{error}");
        }
        let error = declaration(serde_json::json!([map("lib", "usr/lib")])).unwrap_err();
        assert!(error.contains("no x86_64 loader"), "{error}");
    }

    #[test]
    fn binds_only_named_host_resources_without_the_host_root() {
        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path().join("agent.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&agent).unwrap();
        let binds = vec!["ssh-agent".to_owned(), "project-rw".to_owned()];
        let sandbox = sandbox(dir.path(), &[], &binds);
        let env = |k: &str| match k {
            "SSH_AUTH_SOCK" => Some(agent.clone().into_os_string()),
            "DISPLAY" => Some(":0".into()),
            _ => None,
        };
        let command = command(Path::new("bwrap"), &sandbox, &env).unwrap();
        let args: Vec<_> = command.get_args().map(|a| a.to_string_lossy()).collect();
        let joined = args.join(" ");
        assert!(!joined.contains("--bind / /") && !joined.contains("--ro-bind / /"));
        assert!(joined.contains(&format!("--ro-bind {0} {0}", agent.display())));
        assert!(joined.contains(&format!("--bind {0} {0}", dir.path().display())));
        assert!(joined.contains(&format!("--setenv SSH_AUTH_SOCK {}", agent.display())));
        assert!(joined.contains("--clearenv") && !joined.contains("DISPLAY"));
        for flag in [
            "--unshare-ipc",
            "--new-session",
            "--proc /proc",
            "--dev /dev",
            "--tmpfs /dev/shm",
            "--tmpfs /tmp",
            "--symlink usr/lib64 /lib64",
        ] {
            assert!(joined.contains(flag), "{flag}");
        }

        let missing = vec!["tmux".to_owned()];
        let error = command_error(&sandbox_with(&sandbox, &missing), &env);
        assert_eq!(error.code, "PRECONDITIONS_CHANGED");
        let x11 = vec!["x11".to_owned()];
        let remote = |k: &str| (k == "DISPLAY").then(|| "remote:0".into());
        assert!(
            command_error(&sandbox_with(&sandbox, &x11), &remote)
                .message
                .contains("local DISPLAY")
        );
        let file = dir.path().join("plain");
        fs::write(&file, "").unwrap();
        let fake = |k: &str| (k == "SSH_AUTH_SOCK").then(|| file.clone().into_os_string());
        let agent_only = vec!["ssh-agent".to_owned()];
        assert!(
            command_error(&sandbox_with(&sandbox, &agent_only), &fake)
                .message
                .contains("wrong type")
        );
    }

    #[test]
    fn mapping_symlinks_stay_in_locked_store_paths() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::create_dir_all(a.join("lib")).unwrap();
        fs::create_dir_all(b.join("lib")).unwrap();
        fs::write(b.join("lib/libx.so"), "x").unwrap();
        std::os::unix::fs::symlink("lib", a.join("lib64")).unwrap();
        fs::write(a.join("lib/liby.so"), "y").unwrap();
        std::os::unix::fs::symlink("/nix/store/a-out/lib/liby.so", a.join("lib/libz.so")).unwrap();
        std::os::unix::fs::symlink("/nix/store/b-out/lib/libx.so", a.join("lib/libx.so")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", a.join("lib/passwd")).unwrap();
        std::os::unix::fs::symlink("../../b/lib/libx.so", a.join("lib/up")).unwrap();
        let roots = vec![
            (a.clone(), PathBuf::from("/nix/store/a-out")),
            (b.clone(), PathBuf::from("/nix/store/b-out")),
        ];
        assert_eq!(
            resolve(&a.join("lib64/libz.so"), &roots).unwrap(),
            a.join("lib/liby.so")
        );
        // Another locked output is still outside this mapping's own output.
        assert!(
            resolve(&a.join("lib64/libx.so"), &roots)
                .unwrap_err()
                .contains("leaves the locked output /nix/store/a-out")
        );
        assert_eq!(
            resolve(&b.join("lib/libx.so"), &roots).unwrap(),
            b.join("lib/libx.so")
        );
        assert!(
            resolve(&a.join("lib/passwd"), &roots)
                .unwrap_err()
                .contains("leaves")
        );
        assert!(
            resolve(&a.join("lib/up"), &roots)
                .unwrap_err()
                .contains("escapes")
        );
        assert!(resolve(Path::new("/etc/passwd"), &roots).is_err());
    }

    #[test]
    fn project_binds_reject_root_and_home() {
        let dir = tempfile::tempdir().unwrap();
        let ro = vec!["project-ro".to_owned()];
        let mut base = sandbox(dir.path(), &[], &ro);
        for project in [
            PathBuf::from("/"),
            base.home.clone(),
            PathBuf::from("/home"),
        ] {
            base.project = project;
            assert!(
                command_error(&base, &|_| None)
                    .message
                    .contains("whole home")
            );
        }
    }

    #[test]
    fn project_binds_reject_a_symlinked_home() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("data/user");
        fs::create_dir_all(&real).unwrap();
        let link = dir.path().join("home-link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let ro = vec!["project-ro".to_owned()];
        let mut base = sandbox(dir.path(), &[], &ro);
        base.home = link;
        for project in [real.clone(), dir.path().join("data")] {
            base.project = project;
            assert!(
                command_error(&base, &|_| None)
                    .message
                    .contains("whole home")
            );
        }
        base.project = real.join("project");
        fs::create_dir_all(&base.project).unwrap();
        assert!(command(Path::new("bwrap"), &base, &|_| None).is_ok());
    }

    fn sandbox_with<'a>(base: &Sandbox, binds: &'a [String]) -> Sandbox<'a> {
        Sandbox {
            store: base.store.clone(),
            mappings: base.mappings.clone(),
            roots: base.roots.clone(),
            extra: base.extra.clone(),
            binds,
            project: base.project.clone(),
            home: base.home.clone(),
            uid: base.uid,
            path: base.path.clone(),
            protected: base.protected.clone(),
        }
    }

    fn command_error(sandbox: &Sandbox, env: &dyn Fn(&str) -> Option<OsString>) -> Failure {
        command(Path::new("bwrap"), sandbox, env).unwrap_err()
    }

    fn arguments(command: &Command) -> Vec<String> {
        command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn the_network_namespace_is_shared_only_with_the_network_bind() {
        let dir = tempfile::tempdir().unwrap();
        for (binds, isolated) in [(vec![], true), (vec!["network".to_owned()], false)] {
            let args = arguments(
                &command(
                    Path::new("bwrap"),
                    &sandbox(dir.path(), &[], &binds),
                    &|_| None,
                )
                .unwrap(),
            );
            assert_eq!(args.iter().any(|a| a == "--unshare-net"), isolated);
        }
    }

    #[test]
    fn a_project_is_bound_before_everything_it_could_cover() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("home/project");
        fs::create_dir_all(&project).unwrap();
        let binds = vec!["project-rw".to_owned()];
        let mut sandbox = sandbox(dir.path(), &[], &binds);
        sandbox.home = dir.path().join("home");
        sandbox.project = project.clone();
        sandbox.store = vec![(dir.path().join("object"), "/nix/store/object".into())];
        let args = arguments(&command(Path::new("bwrap"), &sandbox, &|_| None).unwrap());
        let at = |text: &str| args.iter().position(|a| a == text).unwrap();
        let project = project.to_str().unwrap();
        assert!(at(sandbox.home.to_str().unwrap()) < at(project));
        assert!(at(project) < at("/nix/store/object"));
        assert!(at("/nix/store/object") < at("--chdir"));
        assert_eq!(args[at("--chdir") + 1], project);
    }

    #[test]
    fn a_project_must_not_overlap_protected_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for path in ["home/work/repo", "home/.config/systemd", "state/vug", "run"] {
            fs::create_dir_all(root.join(path)).unwrap();
        }
        std::os::unix::fs::symlink(root.join("state"), root.join("home/work/link")).unwrap();
        std::os::unix::fs::symlink(root.join("home/work"), root.join("trust.toml")).unwrap();
        let runtime = root.join("run");
        let env = |name: &str| (name == "XDG_RUNTIME_DIR").then(|| runtime.clone().into());
        for bind in ["project-ro", "project-rw"] {
            let binds = vec![bind.to_owned()];
            let mut sandbox = sandbox(&root, &[], &binds);
            sandbox.home = root.join("home");
            sandbox.protected = vec![
                root.join("state/vug"),
                root.join("home/.config/systemd"),
                root.join("home/other/not-created"),
            ];
            for (project, allowed) in [
                ("home/work/repo", true),
                ("home", false),
                ("", false),
                ("state", false),
                ("state/vug", false),
                ("home/work/link", false),
                ("home/.config", false),
                ("home/other", false),
                ("run", false),
            ] {
                sandbox.project = root.join(project);
                let result = command(Path::new("bwrap"), &sandbox, &env);
                assert_eq!(result.is_ok(), allowed, "{bind} {project}");
            }
            // A protected symlink is covered in its own place and at its target.
            sandbox.protected = vec![root.join("trust.toml")];
            sandbox.project = root.join("home/work/repo");
            assert!(command(Path::new("bwrap"), &sandbox, &env).is_err());
        }
    }

    #[test]
    fn an_output_root_symlink_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir_all(outside.join("lib")).unwrap();
        fs::write(outside.join("lib/libx.so"), "x").unwrap();
        let a = dir.path().join("a");
        std::os::unix::fs::symlink(&outside, &a).unwrap();
        let roots = vec![(a.clone(), PathBuf::from("/nix/store/a-out"))];
        assert!(
            resolve(&a.join("lib/libx.so"), &roots)
                .unwrap_err()
                .contains("itself a symlink")
        );
    }

    #[test]
    fn wayland_binding_requires_a_single_socket_name_in_runtime_dir() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("runtime");
        fs::create_dir_all(&runtime).unwrap();
        let inside = runtime.join("wayland-1");
        let outside = dir.path().join("other.sock");
        let _inside_listener = std::os::unix::net::UnixListener::bind(&inside).unwrap();
        let _outside_listener = std::os::unix::net::UnixListener::bind(&outside).unwrap();

        let binds = vec!["wayland".to_owned()];
        let sandbox = sandbox(dir.path(), &[], &binds);
        for bad in [
            outside.to_string_lossy().into_owned(),
            "../other.sock".to_owned(),
            "wayland-1/".to_owned(),
            ".".to_owned(),
            "..".to_owned(),
            String::new(),
        ] {
            let env = |k: &str| match k {
                "XDG_RUNTIME_DIR" => Some(runtime.clone().into_os_string()),
                "WAYLAND_DISPLAY" => Some(OsString::from(&bad)),
                _ => None,
            };
            let error = command_error(&sandbox, &env);
            assert_eq!(error.code, "PRECONDITIONS_CHANGED", "{bad}");
            assert!(
                error
                    .message
                    .contains("wayland binding requires a socket name in XDG_RUNTIME_DIR"),
                "{bad}: {}",
                error.message
            );
        }

        let ok_env = |k: &str| match k {
            "XDG_RUNTIME_DIR" => Some(runtime.clone().into_os_string()),
            "WAYLAND_DISPLAY" => Some(OsString::from("wayland-1")),
            _ => None,
        };
        let cmd = command(Path::new("bwrap"), &sandbox, &ok_env).unwrap();
        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy()).collect();
        let joined = args.join(" ");
        assert!(joined.contains(&format!("--ro-bind {0} {0}", inside.display())));
    }

    #[test]
    fn x11_binding_passes_canonical_socket_path() {
        struct LinkGuard(PathBuf);
        impl Drop for LinkGuard {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }

        fs::create_dir_all("/tmp/.X11-unix").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let real_socket = dir.path().join("real-x11.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&real_socket).unwrap();
        let canonical = real_socket.canonicalize().unwrap();

        let base = 45000 + (std::process::id() % 10000);
        let (number, link_guard) = (0..1000)
            .find_map(|offset| {
                let n = base + offset;
                let link = PathBuf::from(format!("/tmp/.X11-unix/X{n}"));
                match std::os::unix::fs::symlink(&canonical, &link) {
                    Ok(()) => Some((n, LinkGuard(link))),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                    Err(e) => panic!("cannot create X11 test symlink: {e}"),
                }
            })
            .expect("free X11 test display");

        let binds = vec!["x11".to_owned()];
        let sandbox = sandbox(dir.path(), &[], &binds);
        let display = format!(":{number}");
        let env = |k: &str| (k == "DISPLAY").then(|| OsString::from(&display));
        let cmd = command(Path::new("bwrap"), &sandbox, &env).unwrap();
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let pos = args.windows(3).position(|w| {
            w[0] == "--ro-bind" && Path::new(&w[1]) == canonical && Path::new(&w[2]) == link_guard.0
        });
        assert!(pos.is_some(), "expected canonical X11 bind in {args:?}");
    }
}
