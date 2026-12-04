//! ELF ABI check for `vug record lock`: every SONAME that one process can
//! load must resolve to a single store path.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

const STORE: &str = "/nix/store";
const MAX_OBJECTS: usize = 4096;
const ELF_MAGIC: &[u8] = b"\x7fELF";

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Elf {
    pub interp: Option<String>,
    pub needed: Vec<String>,
    pub rpath: Vec<String>,
    /// `None` without a `DT_RUNPATH` tag; an empty one still disables `DT_RPATH`.
    pub runpath: Option<Vec<String>>,
    pub soname: Option<String>,
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}
fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}
fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}
fn cstr(b: &[u8], at: usize) -> Option<String> {
    let rest = b.get(at..)?;
    let end = rest.iter().position(|c| *c == 0)?;
    String::from_utf8(rest[..end].to_vec()).ok()
}

/// The dynamic-linking fields of a little-endian ELF64 object, or `None`
/// when `bytes` is not one.
pub fn parse(bytes: &[u8]) -> Option<Elf> {
    if !bytes.starts_with(b"\x7fELF") || bytes.get(4) != Some(&2) || bytes.get(5) != Some(&1) {
        return None;
    }
    let phoff = usize::try_from(u64_at(bytes, 0x20)?).ok()?;
    let phentsize = usize::from(u16_at(bytes, 0x36)?);
    let phnum = usize::from(u16_at(bytes, 0x38)?);
    let mut elf = Elf::default();
    let mut loads = Vec::new();
    let mut dynamic = None;
    for i in 0..phnum {
        let ph = phoff.checked_add(i.checked_mul(phentsize)?)?;
        let kind = u32_at(bytes, ph)?;
        let offset = u64_at(bytes, ph + 8)?;
        let vaddr = u64_at(bytes, ph + 16)?;
        let size = u64_at(bytes, ph + 32)?;
        match kind {
            1 => loads.push((vaddr, offset, size)),
            2 => dynamic = Some((offset, size)),
            3 => elf.interp = Some(cstr(bytes, usize::try_from(offset).ok()?)?),
            _ => {}
        }
    }
    let Some((offset, size)) = dynamic else {
        return Some(elf);
    };
    let mut entries = Vec::new();
    let mut at = usize::try_from(offset).ok()?;
    let end = at.checked_add(usize::try_from(size).ok()?)?;
    while at + 16 <= end {
        let tag = u64_at(bytes, at)?;
        if tag == 0 {
            break;
        }
        entries.push((tag, u64_at(bytes, at + 8)?));
        at += 16;
    }
    let strtab = entries.iter().find(|e| e.0 == 5)?.1;
    let strtab = loads
        .iter()
        .find(|(vaddr, _, size)| (*vaddr..vaddr + size).contains(&strtab))
        .map(|(vaddr, offset, _)| strtab - vaddr + offset)?;
    let string = |value: u64| cstr(bytes, usize::try_from(strtab.checked_add(value)?).ok()?);
    for (tag, value) in entries {
        match tag {
            1 => elf.needed.push(string(value)?),
            14 => elf.soname = Some(string(value)?),
            15 | 29 => {
                let dirs = string(value)?
                    .split(':')
                    .filter(|d| !d.is_empty())
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                if tag == 15 {
                    elf.rpath.extend(dirs);
                } else {
                    elf.runpath.get_or_insert_with(Vec::new).extend(dirs);
                }
            }
            _ => {}
        }
    }
    Some(elf)
}

/// Locally realized store objects, with `/nix/store/<name>` found at `root/<name>`.
pub struct Store {
    pub root: PathBuf,
}

impl Store {
    fn actual(&self, logical: &Path) -> Option<PathBuf> {
        Some(self.root.join(logical.strip_prefix(STORE).ok()?))
    }

    /// The store object that finally holds `logical`, following symlinks.
    fn object(&self, logical: &Path) -> Option<(PathBuf, PathBuf)> {
        let actual = fs::canonicalize(self.actual(logical)?).ok()?;
        let root = fs::canonicalize(&self.root).ok()?;
        let name = actual.strip_prefix(&root).ok()?.components().next()?;
        let logical = Path::new(STORE).join(actual.strip_prefix(&root).ok()?);
        Some((Path::new(STORE).join(name), logical))
    }
}

/// Checks one process rooted at the ELF executable `exe` (a store path) that
/// also loads the explicit `plugins`. Every interpreter and `DT_NEEDED` entry
/// must resolve to a store object that parses as ELF, searched the way `ld.so`
/// does: an object's own `DT_RUNPATH` when it has the tag, otherwise its
/// `DT_RPATH` followed by the `DT_RPATH` of each loader that has no
/// `DT_RUNPATH`, then the interpreter's own directory. An entry the search
/// cannot find is satisfied only by a SONAME already loaded along its own
/// chain of loaders (or the interpreter); a library found in the
/// interpreter's directory is checked like any other.
pub fn check_process(store: &Store, exe: &Path, plugins: &[PathBuf]) -> Result<(), String> {
    struct Pending {
        path: PathBuf,
        name: Option<String>,
        inherited: Vec<String>,
        loaders: Vec<String>,
    }
    let mut sonames: BTreeMap<String, BTreeSet<PathBuf>> = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut defaults: Vec<String> = Vec::new();
    let mut interpreters = BTreeSet::new();
    let mut pending: Vec<Pending> = plugins
        .iter()
        .rev()
        .chain([exe.to_owned()].iter())
        .map(|path| Pending {
            path: path.clone(),
            name: None,
            inherited: vec![],
            loaders: vec![],
        })
        .collect();
    while let Some(Pending {
        path,
        name,
        inherited,
        mut loaders,
    }) = pending.pop()
    {
        if !seen.insert(path.clone()) {
            continue;
        }
        if seen.len() > MAX_OBJECTS {
            return Err(format!("{}: too many loaded objects", exe.display()));
        }
        let Some((_, real)) = store.object(&path) else {
            return Err(format!(
                "{}: {} is not in the store",
                exe.display(),
                path.display()
            ));
        };
        let bytes = fs::read(store.actual(&real).unwrap()).map_err(|e| e.to_string())?;
        let elf = parse(&bytes).ok_or_else(|| {
            format!(
                "{}: {} is not a loadable ELF object",
                exe.display(),
                path.display()
            )
        })?;
        let soname = elf.soname.clone().or(name);
        if let Some(soname) = &soname {
            sonames
                .entry(soname.clone())
                .or_default()
                .insert(real.clone());
            loaders.push(soname.clone());
        }
        let origin = real
            .parent()
            .unwrap_or(Path::new("/"))
            .to_string_lossy()
            .into_owned();
        let expand = |dirs: &[String]| -> Vec<String> {
            dirs.iter()
                .map(|d| d.replace("$ORIGIN", &origin).replace("${ORIGIN}", &origin))
                .collect()
        };
        if let Some(interp) = &elf.interp {
            let interp = Path::new(interp);
            if store.object(interp).is_none() {
                return Err(format!(
                    "{}: interpreter {} of {} is not in the store",
                    exe.display(),
                    interp.display(),
                    path.display()
                ));
            }
            if let Some(dir) = interp.parent() {
                defaults.push(dir.to_string_lossy().into_owned());
            }
            let name = interp.file_name().map(|n| n.to_string_lossy().into_owned());
            interpreters.extend(name.clone());
            pending.push(Pending {
                path: interp.to_owned(),
                name,
                inherited: vec![],
                loaders: vec![],
            });
        }
        let (search, chain) = match &elf.runpath {
            None => {
                let chain = expand(&elf.rpath)
                    .into_iter()
                    .chain(inherited)
                    .collect::<Vec<_>>();
                (chain.clone(), chain)
            }
            Some(runpath) => (expand(runpath), inherited),
        };
        for needed in &elf.needed {
            let find = |dirs: &[String]| {
                dirs.iter()
                    .map(|dir| Path::new(dir).join(needed))
                    .find(|candidate| store.object(candidate).is_some())
            };
            let found = match find(&search) {
                Some(found) => found,
                None if loaders.contains(needed) || interpreters.contains(needed) => continue,
                None => find(&defaults).ok_or_else(|| {
                    format!(
                        "{}: {} needs {needed}, which does not resolve in the store",
                        exe.display(),
                        path.display()
                    )
                })?,
            };
            pending.push(Pending {
                path: found,
                name: Some(needed.clone()),
                inherited: chain.clone(),
                loaders: loaders.clone(),
            });
        }
    }
    for (soname, objects) in sonames {
        if objects.len() > 1 {
            return Err(format!(
                "{} loads {soname} from {}",
                exe.display(),
                objects
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(" and ")
            ));
        }
    }
    Ok(())
}

/// Whether `logical` should be checked as an executable: an ELF file, or a
/// name that does not resolve (so the check reports it). Scripts and
/// directories are not processes of their own.
fn executable(store: &Store, logical: &Path) -> bool {
    let Some((_, real)) = store.object(logical) else {
        return true;
    };
    let actual = store.actual(&real).unwrap();
    match fs::read(&actual) {
        Ok(bytes) => bytes.starts_with(ELF_MAGIC),
        Err(_) => !actual.is_dir(),
    }
}

/// Collects the executables under the store directory `dir`, descending into
/// subdirectories and symlinked directories once each. An entry that leaves
/// the store is collected so the check reports it.
fn executables(
    store: &Store,
    dir: &Path,
    found: &mut Vec<PathBuf>,
    visited: &mut BTreeSet<PathBuf>,
) {
    let Some((_, real)) = store.object(dir) else {
        return;
    };
    if !visited.insert(real.clone()) || visited.len() > MAX_OBJECTS {
        return;
    }
    let Some(Ok(entries)) = store.actual(&real).map(fs::read_dir) else {
        return;
    };
    let mut names = entries.flatten().map(|e| e.file_name()).collect::<Vec<_>>();
    names.sort();
    for name in names {
        let logical = dir.join(name);
        let is_dir = store
            .object(&logical)
            .and_then(|(_, real)| store.actual(&real))
            .is_some_and(|actual| actual.is_dir());
        if is_dir {
            executables(store, &logical, found, visited);
        } else if executable(store, &logical) {
            found.push(logical);
        }
    }
}

/// Checks the ELF files under `bin/` and `libexec/` of each output, each with
/// the explicit plugins declared for its output, and that the libraries an
/// FHS profile places in `/usr` have one store path per SONAME.
pub fn check(
    store: &Store,
    outputs: &[&str],
    plugins: &[(&str, &str)],
    fhs: &[(&str, &str)],
) -> Result<(), String> {
    for output in outputs {
        let loaded = plugins
            .iter()
            .filter(|(owner, _)| owner == output)
            .map(|(_, plugin)| PathBuf::from(plugin))
            .collect::<Vec<_>>();
        let mut found = vec![];
        let mut visited = BTreeSet::new();
        for dir in ["bin", "libexec"] {
            executables(
                store,
                &Path::new(output).join(dir),
                &mut found,
                &mut visited,
            );
        }
        for logical in &found {
            check_process(store, logical, &loaded)?;
        }
        let checked = !found.is_empty();
        // An output without executables still loads its plugins together.
        if !checked && let Some((first, rest)) = loaded.split_first() {
            check_process(store, first, rest)?;
        }
    }
    let mut sonames: BTreeMap<String, BTreeSet<PathBuf>> = BTreeMap::new();
    for (source, to) in fhs {
        if !to.starts_with("usr/lib") {
            continue;
        }
        let source = Path::new(source);
        let files: Vec<PathBuf> = match store.actual(source).map(fs::read_dir) {
            Some(Ok(entries)) => entries
                .flatten()
                .map(|e| source.join(e.file_name()))
                .collect(),
            _ => vec![source.to_owned()],
        };
        for file in files {
            let Some((object, real)) = store.object(&file) else {
                continue;
            };
            let Ok(bytes) = fs::read(store.actual(&real).unwrap()) else {
                continue;
            };
            if !bytes.starts_with(ELF_MAGIC) {
                continue;
            }
            let elf = parse(&bytes).ok_or_else(|| {
                format!(
                    "FHS library {} is not a loadable ELF object",
                    file.display()
                )
            })?;
            if let Some(soname) = elf.soname {
                sonames.entry(soname).or_default().insert(object);
            }
        }
    }
    for (soname, objects) in sonames {
        if objects.len() > 1 {
            return Err(format!(
                "FHS libraries provide {soname} from {}",
                objects
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(" and ")
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal ELF64 shared object with the given dynamic fields.
    fn elf(soname: Option<&str>, needed: &[&str], runpath: &[&str]) -> Vec<u8> {
        elf_with(soname, needed, &[], runpath, None)
    }

    /// A minimal ELF64 object with `DT_RPATH`, `DT_RUNPATH`, and `PT_INTERP`.
    fn elf_with(
        soname: Option<&str>,
        needed: &[&str],
        rpath: &[&str],
        runpath: &[&str],
        interp: Option<&str>,
    ) -> Vec<u8> {
        let mut strtab = vec![0u8];
        let mut add = |s: &str| {
            let at = strtab.len() as u64;
            strtab.extend(s.as_bytes());
            strtab.push(0);
            at
        };
        let mut dynamic: Vec<(u64, u64)> = needed.iter().map(|n| (1, add(n))).collect();
        if let Some(s) = soname {
            dynamic.push((14, add(s)));
        }
        if !rpath.is_empty() {
            dynamic.push((15, add(&rpath.join(":"))));
        }
        if !runpath.is_empty() {
            dynamic.push((29, add(&runpath.join(":"))));
        }
        let interp_at = interp.map(&mut add);
        let phnum = 2 + usize::from(interp.is_some());
        let dyn_off = 64 + phnum * 56;
        let str_off = dyn_off + (dynamic.len() + 2) * 16;
        dynamic.push((5, str_off as u64));
        dynamic.push((0, 0));
        let total = str_off + strtab.len();
        let mut b = vec![0u8; 64];
        b[..4].copy_from_slice(b"\x7fELF");
        b[4] = 2;
        b[5] = 1;
        b[6] = 1;
        b[16] = 3;
        b[0x20..0x28].copy_from_slice(&64u64.to_le_bytes());
        b[0x36..0x38].copy_from_slice(&56u16.to_le_bytes());
        b[0x38..0x3a].copy_from_slice(&(phnum as u16).to_le_bytes());
        let ph = |kind: u32, offset: u64, size: u64| {
            let mut p = vec![0u8; 56];
            p[..4].copy_from_slice(&kind.to_le_bytes());
            p[8..16].copy_from_slice(&offset.to_le_bytes());
            p[16..24].copy_from_slice(&offset.to_le_bytes());
            p[32..40].copy_from_slice(&size.to_le_bytes());
            p
        };
        b.extend(ph(1, 0, total as u64));
        b.extend(ph(2, dyn_off as u64, ((dynamic.len()) * 16) as u64));
        if let Some(at) = interp_at {
            b.extend(ph(3, str_off as u64 + at, 1));
        }
        for (tag, value) in dynamic {
            b.extend(tag.to_le_bytes());
            b.extend(value.to_le_bytes());
        }
        b.extend(strtab);
        b
    }

    fn put(root: &Path, logical: &str, bytes: &[u8]) {
        let path = root.join(logical.strip_prefix("/nix/store/").unwrap());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn parses_dynamic_fields() {
        let parsed = parse(&elf(
            Some("libx.so.1"),
            &["libc.so.6"],
            &["/nix/store/a/lib"],
        ))
        .unwrap();
        assert_eq!(parsed.soname.as_deref(), Some("libx.so.1"));
        assert_eq!(parsed.needed, ["libc.so.6"]);
        assert_eq!(parsed.runpath, Some(vec!["/nix/store/a/lib".to_owned()]));
        assert!(parsed.rpath.is_empty());
        let parsed = parse(&elf_with(
            None,
            &[],
            &["/nix/store/r/lib"],
            &["/nix/store/u/lib"],
            Some("/nix/store/g/lib/ld-linux-x86-64.so.2"),
        ))
        .unwrap();
        assert_eq!(parsed.rpath, ["/nix/store/r/lib"]);
        assert_eq!(parsed.runpath, Some(vec!["/nix/store/u/lib".to_owned()]));
        assert_eq!(
            parsed.interp.as_deref(),
            Some("/nix/store/g/lib/ld-linux-x86-64.so.2")
        );
        assert!(parse(b"#!/bin/sh\n").is_none());
    }

    #[test]
    fn one_process_must_load_each_soname_from_one_store_path() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store {
            root: dir.path().to_owned(),
        };
        put(
            dir.path(),
            "/nix/store/z1/lib/libz.so.1",
            &elf(Some("libz.so.1"), &[], &[]),
        );
        put(
            dir.path(),
            "/nix/store/z2/lib/libz.so.1",
            &elf(Some("libz.so.1"), &[], &[]),
        );
        put(
            dir.path(),
            "/nix/store/f/lib/libfoo.so",
            &elf(Some("libfoo.so"), &["libz.so.1"], &["/nix/store/z2/lib"]),
        );
        put(
            dir.path(),
            "/nix/store/ok/bin/app",
            &elf(None, &["libz.so.1"], &["/nix/store/z1/lib"]),
        );
        put(
            dir.path(),
            "/nix/store/bad/bin/app",
            &elf(
                None,
                &["libz.so.1", "libfoo.so"],
                &["/nix/store/z1/lib", "/nix/store/f/lib"],
            ),
        );
        assert!(check(&store, &["/nix/store/ok"], &[], &[]).is_ok());
        let error = check(&store, &["/nix/store/bad"], &[], &[]).unwrap_err();
        assert!(
            error.contains("libz.so.1") && error.contains("z2"),
            "{error}"
        );
        let error = check(
            &store,
            &[],
            &[],
            &[
                ("/nix/store/z1/lib", "usr/lib"),
                ("/nix/store/z2/lib/libz.so.1", "usr/lib/libz.so.1"),
            ],
        )
        .unwrap_err();
        assert!(error.contains("FHS"), "{error}");
    }

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store {
            root: dir.path().to_owned(),
        };
        (dir, store)
    }

    #[test]
    fn unresolved_interpreters_and_libraries_fail() {
        let (dir, store) = store();
        put(
            dir.path(),
            "/nix/store/a/bin/app",
            &elf(None, &["libmissing.so.1"], &["/nix/store/a/lib"]),
        );
        let error = check(&store, &["/nix/store/a"], &[], &[]).unwrap_err();
        assert!(error.contains("needs libmissing.so.1"), "{error}");
        put(
            dir.path(),
            "/nix/store/b/bin/app",
            &elf_with(None, &[], &[], &[], Some("/lib64/ld-linux-x86-64.so.2")),
        );
        let error = check(&store, &["/nix/store/b"], &[], &[]).unwrap_err();
        assert!(error.contains("interpreter /lib64"), "{error}");
        put(
            dir.path(),
            "/nix/store/g/lib/ld-linux-x86-64.so.2",
            &elf(Some("ld-linux-x86-64.so.2"), &[], &[]),
        );
        put(
            dir.path(),
            "/nix/store/g/lib/libc.so.6",
            &elf(Some("libc.so.6"), &[], &[]),
        );
        put(
            dir.path(),
            "/nix/store/c/bin/app",
            &elf_with(
                None,
                &["libc.so.6"],
                &[],
                &[],
                Some("/nix/store/g/lib/ld-linux-x86-64.so.2"),
            ),
        );
        assert!(check(&store, &["/nix/store/c"], &[], &[]).is_ok());
    }

    #[test]
    fn runpath_replaces_rpath_and_rpath_is_inherited() {
        let (dir, store) = store();
        for out in ["z1", "z2"] {
            put(
                dir.path(),
                &format!("/nix/store/{out}/lib/libz.so.1"),
                &elf(Some("libz.so.1"), &[], &[]),
            );
        }
        // DT_RUNPATH wins over DT_RPATH, so libz comes from z2, not z1.
        put(
            dir.path(),
            "/nix/store/f/lib/libfoo.so",
            &elf_with(
                Some("libfoo.so"),
                &["libz.so.1"],
                &["/nix/store/z1/lib"],
                &["/nix/store/z2/lib"],
                None,
            ),
        );
        put(
            dir.path(),
            "/nix/store/a/bin/app",
            &elf_with(
                None,
                &["libfoo.so", "libz.so.1"],
                &["/nix/store/f/lib", "/nix/store/z1/lib"],
                &[],
                None,
            ),
        );
        let error = check(&store, &["/nix/store/a"], &[], &[]).unwrap_err();
        assert!(error.contains("z1") && error.contains("z2"), "{error}");
        // Without its own DT_RUNPATH, libbar searches the executable's DT_RPATH.
        put(
            dir.path(),
            "/nix/store/b/lib/libbar.so",
            &elf(Some("libbar.so"), &["libz.so.1"], &[]),
        );
        put(
            dir.path(),
            "/nix/store/e/bin/app",
            &elf_with(
                None,
                &["libbar.so"],
                &["/nix/store/b/lib", "/nix/store/z1/lib"],
                &[],
                None,
            ),
        );
        assert!(check(&store, &["/nix/store/e"], &[], &[]).is_ok());
        // DT_RUNPATH on the executable is not inherited by libbar.
        put(
            dir.path(),
            "/nix/store/r/bin/app",
            &elf(
                None,
                &["libbar.so"],
                &["/nix/store/b/lib", "/nix/store/z1/lib"],
            ),
        );
        let error = check(&store, &["/nix/store/r"], &[], &[]).unwrap_err();
        assert!(error.contains("needs libz.so.1"), "{error}");
    }

    #[test]
    fn explicit_plugins_join_the_process() {
        let (dir, store) = store();
        for out in ["z1", "z2"] {
            put(
                dir.path(),
                &format!("/nix/store/{out}/lib/libz.so.1"),
                &elf(Some("libz.so.1"), &[], &[]),
            );
        }
        put(
            dir.path(),
            "/nix/store/a/bin/app",
            &elf(None, &["libz.so.1"], &["/nix/store/z1/lib"]),
        );
        put(
            dir.path(),
            "/nix/store/p/lib/plugin.so",
            &elf(None, &["libz.so.1"], &["/nix/store/z2/lib"]),
        );
        assert!(check(&store, &["/nix/store/a"], &[], &[]).is_ok());
        let plugins = [("/nix/store/a", "/nix/store/p/lib/plugin.so")];
        let error = check(&store, &["/nix/store/a"], &plugins, &[]).unwrap_err();
        assert!(error.contains("z1") && error.contains("z2"), "{error}");
        let missing = [("/nix/store/a", "/nix/store/p/lib/absent.so")];
        assert!(check(&store, &["/nix/store/a"], &missing, &[]).is_err());
    }

    #[test]
    fn an_empty_runpath_still_disables_rpath() {
        let (dir, store) = store();
        put(
            dir.path(),
            "/nix/store/z1/lib/libz.so.1",
            &elf(Some("libz.so.1"), &[], &[]),
        );
        let bytes = elf_with(None, &["libz.so.1"], &["/nix/store/z1/lib"], &[""], None);
        assert_eq!(parse(&bytes).unwrap().runpath, Some(vec![]));
        assert_eq!(parse(&elf(None, &[], &[])).unwrap().runpath, None);
        put(dir.path(), "/nix/store/a/bin/app", &bytes);
        let error = check(&store, &["/nix/store/a"], &[], &[]).unwrap_err();
        assert!(error.contains("needs libz.so.1"), "{error}");
    }

    #[test]
    fn unresolved_entries_are_satisfied_only_along_their_loaders() {
        let (dir, store) = store();
        let interp = "/nix/store/g/lib/ld-linux-x86-64.so.2";
        put(
            dir.path(),
            interp,
            &elf(Some("ld-linux-x86-64.so.2"), &[], &[]),
        );
        put(
            dir.path(),
            "/nix/store/z1/lib/libz.so.1",
            &elf(Some("libz.so.1"), &[], &[]),
        );
        // libfoo needs libz without a search path; another branch loading
        // libz does not satisfy it.
        put(
            dir.path(),
            "/nix/store/f/lib/libfoo.so",
            &elf(Some("libfoo.so"), &["libz.so.1"], &[""]),
        );
        let app = |needed: &[&str], dirs: &[&str]| elf_with(None, needed, &[], dirs, Some(interp));
        put(
            dir.path(),
            "/nix/store/a/bin/app",
            &app(
                &["libfoo.so", "libz.so.1"],
                &["/nix/store/f/lib", "/nix/store/z1/lib"],
            ),
        );
        let error = check(&store, &["/nix/store/a"], &[], &[]).unwrap_err();
        assert!(error.contains("libfoo.so needs libz.so.1"), "{error}");
        // A library found in the interpreter's directory is checked in turn.
        put(
            dir.path(),
            "/nix/store/g/lib/libm.so.6",
            &elf(Some("libm.so.6"), &["libmissing.so"], &[""]),
        );
        put(
            dir.path(),
            "/nix/store/b/bin/app",
            &app(&["libm.so.6"], &[""]),
        );
        let error = check(&store, &["/nix/store/b"], &[], &[]).unwrap_err();
        assert!(error.contains("needs libmissing.so"), "{error}");
        put(
            dir.path(),
            "/nix/store/g/lib/libc.so.6",
            &elf(Some("libc.so.6"), &["ld-linux-x86-64.so.2"], &[""]),
        );
        put(
            dir.path(),
            "/nix/store/c/bin/app",
            &app(&["libc.so.6"], &[""]),
        );
        assert!(check(&store, &["/nix/store/c"], &[], &[]).is_ok());
    }

    #[test]
    fn unparseable_store_objects_fail_and_scripts_are_skipped() {
        let (dir, store) = store();
        put(dir.path(), "/nix/store/l/lib/libbad.so", b"\x7fELF broken");
        put(
            dir.path(),
            "/nix/store/a/bin/app",
            &elf(None, &["libbad.so"], &["/nix/store/l/lib"]),
        );
        let error = check(&store, &["/nix/store/a"], &[], &[]).unwrap_err();
        assert!(error.contains("not a loadable ELF"), "{error}");
        put(dir.path(), "/nix/store/s/bin/run", b"#!/bin/sh\nexit 0\n");
        assert!(check(&store, &["/nix/store/s"], &[], &[]).is_ok());
        let fhs = [("/nix/store/l/lib", "usr/lib")];
        let error = check(&store, &[], &[], &fhs).unwrap_err();
        assert!(error.contains("not a loadable ELF"), "{error}");
    }

    #[test]
    fn plugins_of_an_output_without_executables_are_checked() {
        let (dir, store) = store();
        for out in ["z1", "z2"] {
            put(
                dir.path(),
                &format!("/nix/store/{out}/lib/libz.so.1"),
                &elf(Some("libz.so.1"), &[], &[]),
            );
            put(
                dir.path(),
                &format!("/nix/store/q/lib/{out}.so"),
                &elf(None, &["libz.so.1"], &[&format!("/nix/store/{out}/lib")]),
            );
        }
        let one = [("/nix/store/q", "/nix/store/q/lib/z1.so")];
        assert!(check(&store, &["/nix/store/q"], &one, &[]).is_ok());
        let both = [
            ("/nix/store/q", "/nix/store/q/lib/z1.so"),
            ("/nix/store/q", "/nix/store/q/lib/z2.so"),
        ];
        let error = check(&store, &["/nix/store/q"], &both, &[]).unwrap_err();
        assert!(error.contains("z1") && error.contains("z2"), "{error}");
    }

    #[test]
    fn nested_and_symlinked_executables_are_checked_once() {
        let (dir, store) = store();
        put(
            dir.path(),
            "/nix/store/n/libexec/tool/sub/app",
            &elf(None, &["libmissing.so"], &[]),
        );
        let bin = dir.path().join("n/bin");
        fs::create_dir_all(&bin).unwrap();
        std::os::unix::fs::symlink(".", bin.join("loop")).unwrap();
        std::os::unix::fs::symlink("../libexec/tool", bin.join("tool")).unwrap();
        let error = check(&store, &["/nix/store/n"], &[], &[]).unwrap_err();
        assert!(error.contains("needs libmissing.so"), "{error}");
        std::os::unix::fs::symlink("/", dir.path().join("n/libexec/escape")).unwrap();
        fs::remove_dir_all(dir.path().join("n/libexec/tool")).unwrap();
        let error = check(&store, &["/nix/store/n"], &[], &[]).unwrap_err();
        assert!(error.contains("not in the store"), "{error}");
    }

    #[test]
    fn one_soname_from_two_files_of_one_output_conflicts() {
        let (dir, store) = store();
        for sub in ["a", "b"] {
            put(
                dir.path(),
                &format!("/nix/store/z/lib/{sub}/libz.so.1"),
                &elf(Some("libz.so.1"), &[], &[]),
            );
        }
        put(
            dir.path(),
            "/nix/store/f/lib/libfoo.so",
            &elf(Some("libfoo.so"), &["libz.so.1"], &["/nix/store/z/lib/a"]),
        );
        put(
            dir.path(),
            "/nix/store/e/bin/app",
            &elf_with(
                None,
                &["libfoo.so", "libz.so.1"],
                &["/nix/store/f/lib", "/nix/store/z/lib/b"],
                &[],
                None,
            ),
        );
        let error = check(&store, &["/nix/store/e"], &[], &[]).unwrap_err();
        assert!(
            error.contains("lib/a/libz.so.1") && error.contains("lib/b/libz.so.1"),
            "{error}"
        );
    }
}
