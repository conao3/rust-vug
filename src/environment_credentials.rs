use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use vug::declaration::Backend;

use crate::environment::{self as env, Checked, E, Failure, Host, Manifest};
use crate::environment_cli;
use crate::environment_files::private_dir;
use crate::environment_host as host;
use crate::environment_lock::{Lock, Trust, open_owned};
use crate::environment_units::{self as units, CredentialUnit};

const LIMIT: usize = 1024 * 1024;

pub fn fingerprint(checked: &Checked, ids: &[String]) -> Result<String, E> {
    let secrets: Vec<_> = ids
        .iter()
        .map(|id| {
            let secret = &checked.declaration.secrets[id];
            (
                id,
                &secret.key,
                vug::starlark::sha256(&checked.data[&secret.sops_file]),
            )
        })
        .collect();
    vug::starlark::digest(&(
        secrets,
        &checked.lock.runtime["vug"],
        &checked.lock.runtime["sops"],
        &checked.trust.sops_age_key_file,
    ))
    .map_err(Failure::invalid)
}

pub fn scope(profile: &str, generation: u64) -> String {
    format!("{profile}-{generation}")
}

fn tool(lock: &Lock, name: &str) -> String {
    let entry = &lock.runtime[name];
    format!("{}/{}", entry.store_path, entry.executable)
}

pub fn definition(
    host: &Host,
    checked: &Checked,
    n: u64,
    consumer: &str,
) -> Result<CredentialUnit, E> {
    let profile = &checked.declaration.profile;
    let name = units::credential_unit_name(&profile.id, consumer);
    let path = host.generation(&profile.id, n)?.join("units").join(&name);
    let exec = units::exec(&[
        tool(&checked.lock, "vug"),
        "__home-credentials".into(),
        profile.id.clone(),
        n.to_string(),
        consumer.into(),
    ]);
    let mut config = format!(
        "[Service]\nType=oneshot\nUMask=0077\nLimitCORE=0\nTimeoutStartSec=30s\nExecStart={exec}\n"
    );
    units::fixed_environment(host, &mut config)?;
    if profile.store_backend == Backend::VugOwned {
        units::bind_outputs(
            host,
            checked,
            vec![
                &checked.lock.runtime["vug"].store_path,
                &checked.lock.runtime["sops"].store_path,
            ],
            &mut config,
        )?;
    }
    Ok(CredentialUnit { name, path, config })
}

fn runtime_dir(host: &Host, profile: &str, n: u64, create: bool) -> Result<Option<PathBuf>, E> {
    let root = host::xdg(
        "XDG_RUNTIME_DIR",
        Path::new("/run/user"),
        &host.uid.to_string(),
    )?;
    if !private_dir(&root, host.uid, false)? {
        return if create {
            Err(Failure::io("user runtime directory is unavailable"))
        } else {
            Ok(None)
        };
    }
    let mut path = root;
    for name in [
        "vug".to_owned(),
        "credentials".to_owned(),
        scope(profile, n),
    ] {
        path.push(name);
        if !private_dir(&path, host.uid, create)? {
            return Ok(None);
        }
    }
    Ok(Some(path))
}

fn decrypt(
    host: &Host,
    trust: &Trust,
    manifest: &Manifest,
    dir: &Path,
    id: &str,
    mounted: bool,
) -> Result<Vec<u8>, E> {
    let key_file = trust
        .sops_age_key_file
        .as_ref()
        .ok_or_else(|| Failure::invalid("credentials require sops_age_key_file in trust.toml"))?;
    let key = open_owned(key_file, host.uid, 0o077, LIMIT).map_err(Failure::invalid)?;
    let secret = &manifest.declaration.secrets[id];
    let executable = tool(&manifest.lock, "sops");
    let sandboxed = manifest.declaration.profile.store_backend == Backend::VugOwned && !mounted;
    let mut command = if sandboxed {
        let mut command = environment_cli::mount_command(host, manifest)?;
        command.args(["--unsetenv", "PATH", "--"]).arg(executable);
        command
    } else {
        Command::new(executable)
    };
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH").filter(|_| sandboxed) {
        command.env("PATH", path);
    }
    let mut child = command
        .args(["decrypt", "--input-type", "yaml", "--output-type", "json"])
        .arg(dir.join("encrypted").join(format!("{id}.yaml")))
        .env("SOPS_AGE_KEY_FILE", "/dev/stdin")
        .stdin(Stdio::from(key))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| Failure::io("cannot start the locked SOPS tool"))?;
    let mut output = Vec::new();
    let read = child
        .stdout
        .take()
        .unwrap()
        .take((LIMIT + 1) as u64)
        .read_to_end(&mut output);
    if read.is_err() || output.len() > LIMIT {
        let _ = child.kill();
        let _ = child.wait();
        return Err(Failure::invalid(
            "credential output could not be read within its limit",
        ));
    }
    if !child.wait().map_err(Failure::io)?.success() {
        return Err(Failure::invalid(format!(
            "SOPS could not decrypt credential {id}"
        )));
    }
    select_scalar(&output, &secret.key)
        .map_err(|e| Failure::invalid(format!("credential {id}: {e}")))
}

/// The UTF-8 text of the scalar at `key` in a decrypted SOPS document.
fn select_scalar(document: &[u8], key: &[String]) -> Result<Vec<u8>, String> {
    let mut value: serde_json::Value =
        serde_json::from_slice(document).map_err(|_| "SOPS output is not a document")?;
    for segment in key {
        value = match value {
            serde_json::Value::Object(mut map) => map.remove(segment),
            serde_json::Value::Array(mut items) => segment
                .parse::<usize>()
                .ok()
                .filter(|i| *i < items.len())
                .map(|i| items.swap_remove(i)),
            _ => None,
        }
        .ok_or("key is not present")?;
    }
    match value {
        serde_json::Value::String(text) => Ok(text.into_bytes()),
        serde_json::Value::Number(n) => Ok(n.to_string().into_bytes()),
        serde_json::Value::Bool(b) => Ok(b.to_string().into_bytes()),
        _ => Err("value is not a UTF-8 scalar".into()),
    }
}

pub fn preflight(host: &Host, trust: &Trust, manifest: &Manifest, n: u64) -> Result<(), E> {
    let ids: std::collections::BTreeSet<_> = manifest
        .units
        .values()
        .filter(|unit| unit.generation == n)
        .flat_map(|unit| &unit.credentials)
        .collect();
    let dir = host.generation(&manifest.declaration.profile.id, n)?;
    for id in ids {
        decrypt(host, trust, manifest, &dir, id, false)?;
    }
    Ok(())
}

pub fn worker(host: &Host, profile: &str, n: u64, unit: &str) -> Result<(), E> {
    let dir = host.generation(profile, n)?;
    let lease = environment_cli::lease(&dir)?;
    lease.lock_shared().map_err(Failure::io)?;
    let mut manifest = env::manifest(host, profile, n)?;
    manifest
        .declaration
        .check_target(&host.ctx)
        .map_err(Failure::invalid)?;
    let trust = Trust::load(&host.trust, host.uid).map_err(Failure::invalid)?;
    manifest
        .lock
        .validate(&manifest.declaration, &trust)
        .map_err(Failure::invalid)?;
    let unit = manifest
        .units
        .get(unit)
        .filter(|unit| unit.generation == n && !unit.credentials.is_empty())
        .ok_or_else(|| Failure::invalid("unit does not own credentials in this generation"))?;
    let files = unit
        .credentials
        .iter()
        .map(|id| decrypt(host, &trust, &manifest, &dir, id, true).map(|bytes| (id, bytes)))
        .collect::<Result<Vec<_>, _>>()?;
    let target = runtime_dir(host, profile, n, true)?.unwrap();
    for (id, bytes) in files {
        env::save(&target.join(id), &bytes)?;
    }
    Ok(())
}

pub fn collect(host: &Host, profile: &str, n: u64) -> Result<(), E> {
    if let Some(path) = runtime_dir(host, profile, n, false)? {
        std::fs::remove_dir_all(path).map_err(Failure::io)?;
    }
    Ok(())
}

#[cfg(test)]
mod scalar_tests {
    use super::select_scalar;

    #[test]
    fn credentials_must_be_scalars() {
        let doc = br#"{"db":{"password":"p\u00e4ss","port":5432,"tls":true,"opts":{"a":1},"list":["x"],"none":null}}"#;
        let key = |k: &[&str]| k.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            select_scalar(doc, &key(&["db", "password"])).unwrap(),
            "p\u{e4}ss".as_bytes()
        );
        assert_eq!(select_scalar(doc, &key(&["db", "port"])).unwrap(), b"5432");
        assert_eq!(
            select_scalar(doc, &key(&["db", "list", "0"])).unwrap(),
            b"x"
        );
        for bad in [
            &["db", "opts"][..],
            &["db", "list"],
            &["db", "none"],
            &["db", "missing"],
        ] {
            assert!(select_scalar(doc, &key(bad)).is_err());
        }
        assert!(select_scalar(b"\xff", &key(&["a"])).is_err());
    }
}
