//! Detects paths that Home Manager places in the user's home directory.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use super::{E, Failure, Host};

pub(super) fn home_manager_owns(host: &Host, path: &str) -> Result<bool, E> {
    let profile = host.home.join(".local/state/nix/profiles/home-manager");
    let mut bases = vec![profile.join("home-files")];
    let service = format!("/etc/systemd/system/home-manager-{}.service", host.ctx.user);
    let mut units = vec![PathBuf::from(&service)];
    units.extend(entries(Path::new(&format!("{service}.d")))?);
    for dir in user_unit_dirs(
        &host.home,
        host.unit_dir(),
        std::env::var_os("XDG_DATA_HOME"),
        std::env::var_os("XDG_DATA_DIRS"),
    ) {
        units.extend(drop_ins(&dir)?);
    }
    for unit in units {
        bases.extend(activation_generations(&unit)?);
    }
    placed(&bases, path)
}

fn entries(dir: &Path) -> Result<Vec<PathBuf>, E> {
    match fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|entry| Ok(entry.map_err(Failure::io)?.path()))
            .collect(),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(vec![])
        }
        Err(error) => Err(Failure::io(error)),
    }
}

/// The user unit directories that can hold Home Manager drop-ins: the user's
/// configuration, `/etc/systemd/user`, and `systemd/user` under the user's
/// data directory and each `$XDG_DATA_DIRS` entry (as upstream Home Manager's
/// `startAsUserService` places them).
fn user_unit_dirs(
    home: &Path,
    configured: PathBuf,
    data_home: Option<std::ffi::OsString>,
    data_dirs: Option<std::ffi::OsString>,
) -> Vec<PathBuf> {
    let data_home = data_home
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .unwrap_or_else(|| home.join(".local/share"));
    let data_dirs = data_dirs
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    [
        configured,
        PathBuf::from("/etc/systemd/user"),
        data_home.join("systemd/user"),
    ]
    .into_iter()
    .chain(
        std::env::split_paths(&data_dirs)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join("systemd/user")),
    )
    .collect()
}

/// The files in each `*.d` drop-in directory of a systemd unit directory.
fn drop_ins(units: &Path) -> Result<Vec<PathBuf>, E> {
    let mut files = vec![];
    for dir in entries(units)? {
        if dir.extension().is_some_and(|e| e == "d") && dir.is_dir() {
            files.extend(entries(&dir)?);
        }
    }
    Ok(files)
}

/// Whether any base places `path` or one of its ancestor directories or links.
fn placed(bases: &[PathBuf], path: &str) -> Result<bool, E> {
    let relative = Path::new(path);
    for base in bases {
        for owned in relative.ancestors().filter(|p| !p.as_os_str().is_empty()) {
            match fs::symlink_metadata(base.join(owned)) {
                // A real directory above `path` only groups entries; a link or file owns the subtree.
                Ok(m) if owned == relative || !m.is_dir() => return Ok(true),
                Ok(_) => (),
                Err(error)
                    if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
                Err(error) => return Err(Failure::io(error)),
            }
        }
    }
    Ok(false)
}

/// The `home-files` of every Home Manager generation a unit file or drop-in
/// activates: an `<generation>/activate` command, a generation passed to the
/// upstream NixOS `hm-setup-env` wrapper, or one named inside a store script
/// the unit runs.
fn activation_generations(unit: &Path) -> Result<Vec<PathBuf>, E> {
    // A drop-in linked from Home Manager's files is owned by the generation
    // its link targets name, whatever the file says.
    let mut bases = vec![];
    let mut link = unit.to_owned();
    for _ in 0..40 {
        let Ok(target) = fs::read_link(&link) else {
            break;
        };
        link = link.parent().unwrap_or(Path::new("/")).join(target);
        bases.extend(generations_in(&link.to_string_lossy()));
    }
    if let Ok(real) = fs::canonicalize(unit) {
        bases.extend(generations_in(&real.to_string_lossy()));
    }
    let Some(text) = read_small(unit)? else {
        bases.sort();
        bases.dedup();
        return Ok(bases);
    };
    bases.extend(generations_in(&text));
    for script in store_tokens(&text) {
        let script = Path::new(script);
        if script.is_file()
            && let Some(text) = read_small(script)?
        {
            bases.extend(generations_in(&text));
        }
    }
    bases.sort();
    bases.dedup();
    Ok(bases)
}

fn read_small(path: &Path) -> Result<Option<String>, E> {
    match fs::metadata(path) {
        Ok(m) if m.is_file() && m.len() <= 1 << 20 => (),
        Ok(_) => return Ok(None),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(error) => return Err(Failure::io(error)),
    }
    match fs::read(path) {
        Ok(bytes) => Ok(String::from_utf8(bytes).ok()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Failure::io(error)),
    }
}

fn store_tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| {
        c.is_ascii_whitespace() || matches!(c, '"' | '\'' | '=' | ';' | '(' | ')' | '$' | '{' | '}')
    })
    .filter(|token| token.starts_with("/nix/store/"))
}

fn generations_in(text: &str) -> Vec<PathBuf> {
    store_tokens(text)
        .filter_map(|token| {
            let object = token.splitn(5, '/').take(4).collect::<Vec<_>>().join("/");
            if let Some(generation) = token.strip_suffix("/activate") {
                Some(Path::new(generation).join("home-files"))
            } else if object.ends_with("-home-manager-generation") {
                Some(Path::new(&object).join("home-files"))
            } else if object.ends_with("-home-manager-files") {
                Some(PathBuf::from(object))
            } else {
                None
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{activation_generations, drop_ins, generations_in, placed, user_unit_dirs};
    use std::fs;
    use std::path::Path;

    #[test]
    pub(super) fn home_manager_owns_ancestors_and_drop_in_generations() {
        let dir = tempfile::tempdir().unwrap();
        let files = dir.path().join("home-files");
        fs::create_dir_all(files.join(".config")).unwrap();
        std::os::unix::fs::symlink("/nix/store/x-nvim", files.join(".config/nvim")).unwrap();
        let bases = [files];
        assert!(placed(&bases, ".config/nvim/init.lua").unwrap());
        assert!(placed(&bases, ".config/nvim").unwrap());
        assert!(!placed(&bases, ".config/git/config").unwrap());
        let drop_in = dir.path().join("override.conf");
        fs::write(
            &drop_in,
            "[Service]\nExecStart=\nExecStart=/nix/store/abc-home-manager-generation/activate\n",
        )
        .unwrap();
        assert_eq!(
            activation_generations(&drop_in).unwrap(),
            [std::path::Path::new(
                "/nix/store/abc-home-manager-generation/home-files"
            )]
        );
    }

    #[test]
    fn home_manager_wrappers_and_user_drop_ins_name_generations() {
        let dir = tempfile::tempdir().unwrap();
        let generation = "/nix/store/abc-home-manager-generation";
        // Upstream NixOS module: ExecStart=<hm-setup-env> <generation>.
        let service = dir.path().join("home-manager-alice.service");
        fs::write(
            &service,
            format!("[Service]\nExecStart=/nix/store/def-hm-setup-env {generation}\n"),
        )
        .unwrap();
        assert_eq!(
            activation_generations(&service).unwrap(),
            [Path::new(generation).join("home-files")]
        );
        // A wrapper script on disk that runs `<generation>/activate`.
        let script = dir.path().join("wrapper");
        fs::write(
            &script,
            format!("#!/bin/sh\nexec \"{generation}/activate\"\n"),
        )
        .unwrap();
        let unit = dir.path().join("wrapped.service");
        fs::write(
            &unit,
            format!("[Service]\nExecStart={}\n", script.display()),
        )
        .unwrap();
        assert!(generations_in(&fs::read_to_string(&unit).unwrap()).is_empty());
        // User-service drop-ins linked from the Home Manager files derivation.
        let units = dir.path().join("user");
        fs::create_dir_all(units.join("app.service.d")).unwrap();
        fs::create_dir_all(units.join("plain.service")).unwrap();
        fs::write(
            units.join("app.service.d/override.conf"),
            "# /nix/store/xyz-home-manager-files/.config/systemd/user/app.service.d/override.conf\n",
        )
        .unwrap();
        let found = drop_ins(&units).unwrap();
        assert_eq!(found, [units.join("app.service.d/override.conf")]);
        assert_eq!(
            activation_generations(&found[0]).unwrap(),
            [Path::new("/nix/store/xyz-home-manager-files")]
        );
        assert!(drop_ins(&dir.path().join("absent")).unwrap().is_empty());
    }

    #[test]
    fn symlinked_drop_ins_are_owned_by_their_link_target() {
        let dir = tempfile::tempdir().unwrap();
        let units = dir.path().join("user");
        fs::create_dir_all(units.join("app.service.d")).unwrap();
        let link = units.join("app.service.d/override.conf");
        std::os::unix::fs::symlink(
            "/nix/store/xyz-home-manager-files/.config/systemd/user/app.service.d/override.conf",
            &link,
        )
        .unwrap();
        assert_eq!(drop_ins(&units).unwrap(), std::slice::from_ref(&link));
        assert_eq!(
            activation_generations(&link).unwrap(),
            [Path::new("/nix/store/xyz-home-manager-files")]
        );
    }

    #[test]
    fn xdg_data_home_replaces_the_local_share_directory() {
        let home = Path::new("/home/alice");
        let dirs = user_unit_dirs(
            home,
            home.join(".config/systemd/user"),
            Some("/data/alice".into()),
            None,
        );
        assert_eq!(dirs[2], Path::new("/data/alice/systemd/user"));
        assert!(!dirs.contains(&home.join(".local/share/systemd/user")));
        for unset in [None, Some("".into()), Some("relative".into())] {
            assert_eq!(
                user_unit_dirs(home, home.join(".config/systemd/user"), unset, None)[2],
                home.join(".local/share/systemd/user")
            );
        }
    }

    #[test]
    fn xdg_data_dirs_hold_user_drop_ins() {
        let home = Path::new("/home/alice");
        let dirs = user_unit_dirs(
            home,
            home.join(".config/systemd/user"),
            None,
            Some("/run/data:relative:/usr/share".into()),
        );
        assert_eq!(
            dirs,
            [
                home.join(".config/systemd/user"),
                Path::new("/etc/systemd/user").to_owned(),
                home.join(".local/share/systemd/user"),
                Path::new("/run/data/systemd/user").to_owned(),
                Path::new("/usr/share/systemd/user").to_owned(),
            ]
        );
        assert!(
            user_unit_dirs(
                home,
                home.join(".config/systemd/user"),
                Some("".into()),
                None
            )
            .contains(&Path::new("/usr/local/share/systemd/user").to_owned())
        );
        let data = tempfile::tempdir().unwrap();
        let units = data.path().join("systemd/user");
        fs::create_dir_all(units.join("app.service.d")).unwrap();
        fs::write(
            units.join("app.service.d/hm.conf"),
            "[Service]\nExecStart=/nix/store/abc-home-manager-generation/activate\n",
        )
        .unwrap();
        let dirs = user_unit_dirs(
            home,
            home.join(".config/systemd/user"),
            None,
            Some(data.path().as_os_str().to_owned()),
        );
        let found = drop_ins(&dirs[3]).unwrap();
        assert_eq!(
            activation_generations(&found[0]).unwrap(),
            [Path::new(
                "/nix/store/abc-home-manager-generation/home-files"
            )]
        );
    }
}
