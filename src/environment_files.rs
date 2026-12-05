use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::Read;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::{
    AtFlags, Mode, OFlags, RenameFlags, fstat, mkdirat, open, openat, readlinkat, renameat_with,
    statat, symlinkat, unlinkat,
};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use vug::starlark::{relative, sha256};

use crate::environment::{E, Failure};

const DIR: OFlags = OFlags::RDONLY
    .union(OFlags::CLOEXEC)
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW);
const MAX_COMPARE: u64 = 16 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub parents: Vec<(u64, u64)>,
    pub missing_parents: usize,
    pub leaf: Leaf,
    pub backup: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "target", rename_all = "snake_case")]
pub enum Leaf {
    Missing,
    Symlink(PathBuf),
    Regular(String),
    Other,
}

impl Leaf {
    pub fn owner(&self, expected: Option<&Path>) -> &'static str {
        match self {
            Self::Missing => "unowned",
            Self::Symlink(p) if Some(p.as_path()) == expected => "vug",
            Self::Symlink(p)
                if p.to_str().is_some_and(|s| {
                    s.starts_with("/nix/store/")
                        && (s.contains("-home-manager-files/")
                            || s.contains("-home-manager-generation/"))
                }) =>
            {
                "home-manager"
            }
            Self::Symlink(p) if p.starts_with("/etc") || p.starts_with("/run/current-system") => {
                "nixos"
            }
            Self::Symlink(_) | Self::Regular(_) => "unmanaged",
            Self::Other => "unknown",
        }
    }
}

struct Parent<'a> {
    dir: OwnedFd,
    leaf: &'a str,
    identities: Vec<(u64, u64)>,
    missing: usize,
}

fn parts(path: &str) -> Result<Vec<&str>, E> {
    if !relative(path) {
        return Err(Failure::invalid("unsafe managed path"));
    }
    Ok(path.split('/').collect())
}

fn parent<'a>(root: &Path, path: &'a str, create: bool) -> Result<Parent<'a>, E> {
    let parts = parts(path)?;
    let (leaf, parents) = parts.split_last().unwrap();
    let mut dir = open(root, DIR, Mode::empty()).map_err(Failure::io)?;
    let mut identities = Vec::with_capacity(parts.len());
    let mut missing = 0;
    for (index, &component) in parents.iter().enumerate() {
        let meta = fstat(&dir).map_err(Failure::io)?;
        identities.push((meta.st_dev as u64, meta.st_ino as u64));
        dir = match openat(&dir, component, DIR, Mode::empty()) {
            Ok(child) => child,
            Err(Errno::NOENT) if create => {
                mkdirat(&dir, component, Mode::from_bits_truncate(0o700)).map_err(Failure::io)?;
                openat(&dir, component, DIR, Mode::empty()).map_err(Failure::io)?
            }
            Err(Errno::NOENT) => {
                missing = parents.len() - index;
                break;
            }
            Err(Errno::NOTDIR | Errno::LOOP) => return Err(Failure::collision(path, "unknown")),
            Err(error) => return Err(Failure::io(error)),
        };
    }
    if missing == 0 {
        let meta = fstat(&dir).map_err(Failure::io)?;
        identities.push((meta.st_dev as u64, meta.st_ino as u64));
    }
    Ok(Parent {
        dir,
        leaf,
        identities,
        missing,
    })
}

fn leaf(p: &Parent<'_>) -> Result<Leaf, E> {
    if p.missing != 0 {
        return Ok(Leaf::Missing);
    }
    match statat(&p.dir, p.leaf, AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => Ok(Leaf::Missing),
        Err(error) => Err(Failure::io(error)),
        Ok(meta) => match meta.st_mode & libc::S_IFMT {
            libc::S_IFLNK => {
                use std::os::unix::ffi::OsStringExt;
                let target = readlinkat(&p.dir, p.leaf, Vec::new()).map_err(Failure::io)?;
                Ok(Leaf::Symlink(PathBuf::from(std::ffi::OsString::from_vec(
                    target.into_bytes(),
                ))))
            }
            libc::S_IFREG if meta.st_size >= 0 && (meta.st_size as u64) <= MAX_COMPARE => {
                let fd = openat(
                    &p.dir,
                    p.leaf,
                    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK,
                    Mode::empty(),
                )
                .map_err(Failure::io)?;
                let file = File::from(fd);
                let mut data = Vec::new();
                file.take(MAX_COMPARE + 1)
                    .read_to_end(&mut data)
                    .map_err(Failure::io)?;
                Ok(Leaf::Regular(format!(
                    "{}:{}:{}",
                    meta.st_dev,
                    meta.st_ino,
                    sha256(&data)
                )))
            }
            _ => Ok(Leaf::Other),
        },
    }
}

fn backup(p: &Parent<'_>) -> Result<bool, E> {
    if p.missing != 0 {
        return Ok(false);
    }
    match statat(
        &p.dir,
        format!("{}.backup", p.leaf),
        AtFlags::SYMLINK_NOFOLLOW,
    ) {
        Ok(_) => Ok(true),
        Err(Errno::NOENT) => Ok(false),
        Err(error) => Err(Failure::io(error)),
    }
}

pub fn snapshot(root: &Path, path: &str) -> Result<Snapshot, E> {
    let p = parent(root, path, false)?;
    Ok(Snapshot {
        leaf: leaf(&p)?,
        backup: backup(&p)?,
        parents: p.identities,
        missing_parents: p.missing,
    })
}

pub fn switch(
    root: &Path,
    path: &str,
    before: &Leaf,
    after: &Leaf,
    identities: &[(u64, u64)],
) -> Result<(), E> {
    let p = parent(root, path, false)?;
    if &leaf(&p)? != before || backup(&p)? || !p.identities.starts_with(identities) {
        return Err(Failure::preconditions(format!(
            "managed path changed: {path}"
        )));
    }
    if before == after {
        return Ok(());
    }
    let p = if p.missing > 0 {
        let created = parent(root, path, true)?;
        if !created.identities.starts_with(identities)
            || leaf(&created)? != Leaf::Missing
            || backup(&created)?
        {
            return Err(Failure::preconditions(format!(
                "managed path changed: {path}"
            )));
        }
        created
    } else {
        p
    };
    match after {
        Leaf::Missing => move_out(&p, before)?,
        Leaf::Symlink(target) => {
            let name = temporary_name();
            symlinkat(target, &p.dir, name.as_str()).map_err(Failure::io)?;
            if before == &Leaf::Missing {
                if let Err(error) = renameat_with(
                    &p.dir,
                    name.as_str(),
                    &p.dir,
                    p.leaf,
                    RenameFlags::NOREPLACE,
                ) {
                    unlinkat(&p.dir, name.as_str(), AtFlags::empty()).map_err(Failure::io)?;
                    return Err(Failure::io(error));
                }
            } else {
                renameat_with(&p.dir, name.as_str(), &p.dir, p.leaf, RenameFlags::EXCHANGE)
                    .map_err(Failure::io)?;
                let displaced = Parent {
                    dir: p.dir.try_clone().map_err(Failure::io)?,
                    leaf: &name,
                    identities: Vec::new(),
                    missing: 0,
                };
                if &leaf(&displaced)? != before {
                    renameat_with(&p.dir, name.as_str(), &p.dir, p.leaf, RenameFlags::EXCHANGE)
                        .map_err(Failure::io)?;
                    unlinkat(&p.dir, name.as_str(), AtFlags::empty()).map_err(Failure::io)?;
                    return Err(Failure::preconditions(format!(
                        "managed path changed: {path}"
                    )));
                }
                unlinkat(&p.dir, name.as_str(), AtFlags::empty()).map_err(Failure::io)?;
            }
        }
        _ => return Err(Failure::invalid("vug can only install managed symlinks")),
    }
    File::from(p.dir).sync_all().map_err(Failure::io)
}

fn move_out(p: &Parent<'_>, before: &Leaf) -> Result<(), E> {
    let name = temporary_name();
    renameat_with(
        &p.dir,
        p.leaf,
        &p.dir,
        name.as_str(),
        RenameFlags::NOREPLACE,
    )
    .map_err(Failure::io)?;
    let displaced = Parent {
        dir: p.dir.try_clone().map_err(Failure::io)?,
        leaf: &name,
        identities: Vec::new(),
        missing: 0,
    };
    if &leaf(&displaced)? != before {
        renameat_with(
            &p.dir,
            name.as_str(),
            &p.dir,
            p.leaf,
            RenameFlags::NOREPLACE,
        )
        .map_err(Failure::io)?;
        return Err(Failure::preconditions(
            "managed link changed during removal",
        ));
    }
    unlinkat(&p.dir, name.as_str(), AtFlags::empty()).map_err(Failure::io)
}

fn temporary_name() -> String {
    format!(
        ".vug-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    )
}

pub fn desktop_entry(state: &Path, entry: &vug::declaration::DesktopEntry) -> Result<Vec<u8>, E> {
    fn value(s: &str) -> String {
        // Preserve leading spaces as well as backslashes in desktop-entry strings.
        s.replace('\\', "\\\\").replace(' ', "\\s")
    }
    fn argument(s: &str) -> String {
        let mut quoted = String::from("\"");
        for c in s.chars() {
            match c {
                '"' | '`' | '$' | '\\' => quoted.push('\\'),
                '%' => quoted.push('%'),
                _ => (),
            }
            quoted.push(c);
        }
        quoted.push('"');
        quoted.replace('\\', "\\\\")
    }
    let program = state.join("current/bin").join(entry.program());
    let program = program
        .to_str()
        .filter(|p| {
            Path::new(p).is_absolute() && !p.contains('=') && !p.chars().any(char::is_control)
        })
        .ok_or_else(|| Failure::invalid("invalid desktop executable path"))?;
    let exec = std::iter::once(program)
        .chain(entry.args.iter().map(String::as_str))
        .map(argument)
        .collect::<Vec<_>>()
        .join(" ");
    let mut text = format!(
        "[Desktop Entry]\nType=Application\nName={}\nExec={exec}\nTerminal={}\nNoDisplay={}\n",
        value(&entry.name),
        entry.terminal,
        entry.no_display
    );
    for (key, field) in [("Icon", &entry.icon), ("Comment", &entry.comment)] {
        if let Some(field) = field {
            writeln!(text, "{key}={}", value(field)).unwrap();
        }
    }
    if !entry.categories.is_empty() {
        writeln!(text, "Categories={};", entry.categories.join(";")).unwrap();
    }
    if text.len() > vug::declaration::FILE_LIMIT {
        return Err(Failure::invalid("desktop entry exceeds size limit"));
    }
    Ok(text.into_bytes())
}

pub fn private_dir(path: &Path, uid: u32, write: bool) -> Result<bool, E> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && meta.uid() == uid && meta.mode() & 0o777 == 0o700 => Ok(true),
        Ok(_) => Err(Failure::invalid(format!(
            "expected UID-owned mode 0700 directory: {}",
            path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !write => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(path)
                .map_err(Failure::io)?;
            Ok(true)
        }
        Err(error) => Err(Failure::io(error)),
    }
}
