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
    pub search: Vec<String>,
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
            15 | 29 => elf.search.extend(
                string(value)?
                    .split(':')
                    .filter(|d| !d.is_empty())
                    .map(str::to_owned),
            ),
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

/// Checks one process rooted at the ELF executable `exe` (a store path).
pub fn check_process(store: &Store, exe: &Path) -> Result<(), String> {
    let mut sonames: BTreeMap<String, BTreeSet<PathBuf>> = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut pending = vec![(exe.to_owned(), None::<String>)];
    while let Some((path, name)) = pending.pop() {
        if !seen.insert(path.clone()) {
            continue;
        }
        if seen.len() > MAX_OBJECTS {
            return Err(format!("{}: too many loaded objects", exe.display()));
        }
        let Some((object, real)) = store.object(&path) else {
            continue;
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
        if let Some(interp) = &elf.interp {
            pending.push((
                PathBuf::from(interp),
                Path::new(interp)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned()),
            ));
        }
        for needed in &elf.needed {
            let found = elf
                .search
                .iter()
                .map(|dir| {
                    Path::new(
                        &dir.replace("$ORIGIN", &origin)
                            .replace("${ORIGIN}", &origin),
                    )
                    .join(needed)
                })
                .find(|candidate| store.object(candidate).is_some());
            if let Some(found) = found {
                pending.push((found, Some(needed.clone())));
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

/// Checks the ELF files under `bin/` and `libexec/` of each output, and that
/// the libraries an FHS profile places in `/usr` have one store path per SONAME.
pub fn check(store: &Store, outputs: &[&str], fhs: &[(&str, &str)]) -> Result<(), String> {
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
                check_process(store, &logical)?;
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
        if !runpath.is_empty() {
            dynamic.push((29, add(&runpath.join(":"))));
        }
        let dyn_off = 64 + 2 * 56;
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
        b[0x38..0x3a].copy_from_slice(&2u16.to_le_bytes());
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
        assert_eq!(parsed.search, ["/nix/store/a/lib"]);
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
        assert!(check(&store, &["/nix/store/ok"], &[]).is_ok());
        let error = check(&store, &["/nix/store/bad"], &[]).unwrap_err();
        assert!(
            error.contains("libz.so.1") && error.contains("z2"),
            "{error}"
        );
        let error = check(
            &store,
            &[],
            &[
                ("/nix/store/z1/lib", "usr/lib"),
                ("/nix/store/z2/lib/libz.so.1", "usr/lib/libz.so.1"),
            ],
        )
        .unwrap_err();
        assert!(error.contains("FHS"), "{error}");
    }
}
