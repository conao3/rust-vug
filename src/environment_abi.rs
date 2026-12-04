//! ELF ABI check for `vug record lock`: every SONAME that one process can
//! load must resolve to a single store path.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

const STORE: &str = "/nix/store";
const MAX_OBJECTS: usize = 4096;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Elf {
    pub interp: Option<String>,
    pub needed: Vec<String>,
    pub rpath: Vec<String>,
    pub runpath: Vec<String>,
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
                let dirs = if tag == 15 {
                    &mut elf.rpath
                } else {
                    &mut elf.runpath
                };
                dirs.extend(
                    string(value)?
                        .split(':')
                        .filter(|d| !d.is_empty())
                        .map(str::to_owned),
                );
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
/// must resolve to a store object, searched the way `ld.so` does: an object's
/// own `DT_RUNPATH` when it has one, otherwise its `DT_RPATH` followed by the
/// `DT_RPATH` of each loader that has no `DT_RUNPATH`, then the interpreter's
/// own directory.
pub fn check_process(store: &Store, exe: &Path, plugins: &[PathBuf]) -> Result<(), String> {
    struct Pending {
        path: PathBuf,
        name: Option<String>,
        inherited: Vec<String>,
    }
    let mut sonames: BTreeMap<String, BTreeSet<PathBuf>> = BTreeMap::new();
    let mut unresolved = Vec::new();
    let mut seen = BTreeSet::new();
    let mut defaults = Vec::new();
    let mut pending: Vec<Pending> = plugins
        .iter()
        .rev()
        .chain([exe.to_owned()].iter())
        .map(|path| Pending {
            path: path.clone(),
            name: None,
            inherited: vec![],
        })
        .collect();
    while let Some(Pending {
        path,
        name,
        inherited,
    }) = pending.pop()
    {
        if !seen.insert(path.clone()) {
            continue;
        }
        if seen.len() > MAX_OBJECTS {
            return Err(format!("{}: too many loaded objects", exe.display()));
        }
        let Some((object, real)) = store.object(&path) else {
            return Err(format!(
                "{}: {} is not in the store",
                exe.display(),
                path.display()
            ));
        };
        let bytes = fs::read(store.actual(&real).unwrap()).map_err(|e| e.to_string())?;
        let Some(elf) = parse(&bytes) else {
            continue;
        };
        let soname = elf.soname.clone().or(name);
        if let Some(soname) = soname {
            sonames.entry(soname).or_default().insert(object);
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
            pending.push(Pending {
                path: interp.to_owned(),
                name: interp.file_name().map(|n| n.to_string_lossy().into_owned()),
                inherited: vec![],
            });
        }
        let (search, chain) = if elf.runpath.is_empty() {
            let chain = expand(&elf.rpath)
                .into_iter()
                .chain(inherited)
                .collect::<Vec<_>>();
            (chain.clone(), chain)
        } else {
            (expand(&elf.runpath), inherited)
        };
        for needed in &elf.needed {
            let found = search
                .iter()
                .map(|dir| Path::new(dir).join(needed))
                .find(|candidate| store.object(candidate).is_some());
            match found {
                Some(found) => pending.push(Pending {
                    path: found,
                    name: Some(needed.clone()),
                    inherited: chain.clone(),
                }),
                None => unresolved.push((path.clone(), needed.clone())),
            }
        }
    }
    for (path, needed) in unresolved {
        // ld.so reuses an object already loaded under the same SONAME, and
        // falls back to the interpreter's own library directory.
        if sonames.contains_key(&needed) {
            continue;
        }
        let fallback = defaults
            .iter()
            .map(|dir| Path::new(dir).join(&needed))
            .find(|candidate| store.object(candidate).is_some());
        match fallback.and_then(|f| store.object(&f)) {
            Some((object, _)) => {
                sonames.entry(needed).or_default().insert(object);
            }
            None => {
                return Err(format!(
                    "{}: {} needs {needed}, which does not resolve in the store",
                    exe.display(),
                    path.display()
                ));
            }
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
        for dir in ["bin", "libexec"] {
            let Some(actual) = store.actual(&Path::new(output).join(dir)) else {
                continue;
            };
            let Ok(entries) = fs::read_dir(actual) else {
                continue;
            };
            for entry in entries.flatten() {
                let logical = Path::new(output).join(dir).join(entry.file_name());
                let loaded = plugins
                    .iter()
                    .filter(|(owner, _)| owner == output)
                    .map(|(_, plugin)| PathBuf::from(plugin))
                    .collect::<Vec<_>>();
                check_process(store, &logical, &loaded)?;
            }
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
            let Some(elf) = fs::read(store.actual(&real).unwrap())
                .ok()
                .and_then(|b| parse(&b))
            else {
                continue;
            };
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
        assert_eq!(parsed.runpath, ["/nix/store/a/lib"]);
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
        assert_eq!(parsed.runpath, ["/nix/store/u/lib"]);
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
}
