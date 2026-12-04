use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::starlark::{Context, digest, identifier, lowercase_hex, relative};

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Declaration {
    pub schema_version: u32,
    pub profile: Profile,
    pub nixpkgs: Nixpkgs,
    #[serde(default)]
    pub overlays: Vec<Overlay>,
    #[serde(default)]
    pub packages: BTreeMap<String, Package>,
    #[serde(default)]
    pub fhs_profiles: BTreeMap<String, FhsProfile>,
    #[serde(default)]
    pub dotfiles: BTreeMap<String, Dotfile>,
    #[serde(default)]
    pub units: BTreeMap<String, Unit>,
    #[serde(default)]
    pub secrets: BTreeMap<String, Secret>,
    #[serde(default)]
    pub commands: BTreeMap<String, Command>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<Os>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub id: String,
    pub kind: Kind,
    pub host: String,
    pub user: String,
    pub system: String,
    pub store_backend: Backend,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    Home,
    Project,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Backend {
    NixDaemon,
    VugOwned,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Nixpkgs {
    pub rev: String,
    pub allow_unfree: bool,
    pub permitted_insecure: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Overlay {
    pub id: String,
    pub visibility: Visibility,
    pub registry_rev: String,
    pub digest: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Visibility {
    Public,
    Private,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Package {
    pub attr: Vec<String>,
    pub outputs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<Plugin>,
}

/// A file of a declared output that the package's processes load explicitly.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Plugin {
    pub output: String,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FhsProfile {
    pub runtime_x86_64: Vec<Mapping>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Mapping {
    pub package: String,
    pub output: String,
    pub from: String,
    pub to: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Dotfile {
    pub owner: VugOwner,
    pub source: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum VugOwner {
    Vug,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Unit {
    pub owner: VugOwner,
    pub package: String,
    pub output: String,
    pub executable: String,
    pub restart_policy: RestartPolicy,
    pub protected: bool,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub credentials: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reload_executable: Option<String>,
    #[serde(default)]
    pub reload_args: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RestartPolicy {
    Reload,
    Restart,
    NextLogin,
    Manual,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Secret {
    pub sops_file: String,
    pub key: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_executable: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fhs_profile: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub bind: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Os {
    pub candidate: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub postprocess: Option<String>,
}

pub fn check(pass: bool, message: impl FnOnce() -> String) -> Result<(), String> {
    if pass { Ok(()) } else { Err(message()) }
}

pub fn set<T: Ord>(values: &mut [T], name: &str) -> Result<(), String> {
    values.sort();
    check(!values.windows(2).any(|w| w[0] == w[1]), || {
        format!("{name}: duplicate entry")
    })
}

pub fn output_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'-'))
}

pub fn unit_name(value: &str) -> bool {
    value
        .strip_prefix("vug-")
        .and_then(|v| v.strip_suffix(".service"))
        .is_some_and(identifier)
        && !value.starts_with("vug-apply-")
}

pub fn overlaps(a: &str, b: &str) -> bool {
    a == b
        || a.strip_prefix(b).is_some_and(|v| v.starts_with('/'))
        || b.strip_prefix(a).is_some_and(|v| v.starts_with('/'))
}

pub fn executable_and_args(path: &str, args: &[String]) -> bool {
    // An argv vector is not permission to embed a shell command or an interpreter script.
    let name = path.rsplit('/').next().unwrap_or(path);
    let shell = matches!(
        name,
        "sh" | "bash"
            | "dash"
            | "ash"
            | "zsh"
            | "fish"
            | "ksh"
            | "csh"
            | "tcsh"
            | "busybox"
            | "env"
    );
    relative(path) && !shell && !args.iter().any(|arg| arg.contains(['\0', '\n', '\r']))
}

impl Declaration {
    pub fn parse(data: serde_json::Value) -> Result<Self, String> {
        let mut declaration: Self = serde_json::from_value(data).map_err(|e| e.to_string())?;
        declaration.validate()?;
        Ok(declaration)
    }

    pub fn digest(&self) -> Result<String, String> {
        digest(self)
    }

    pub fn check_target(&self, ctx: &Context) -> Result<(), String> {
        let profile = &self.profile;
        check(
            profile.user == ctx.user && profile.host == ctx.host && profile.system == ctx.system,
            || "profile does not match the local host, user or system".into(),
        )
    }

    fn validate(&mut self) -> Result<(), String> {
        let profile = &self.profile;
        check(self.schema_version == 1, || {
            "unsupported declaration schema".into()
        })?;
        check(
            identifier(&profile.id)
                && profile.host.split('.').all(|part| {
                    !part.is_empty()
                        && part.len() <= 63
                        && !part.starts_with('-')
                        && !part.ends_with('-')
                        && part
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                })
                && !profile.user.is_empty()
                && profile.system == "x86_64-linux",
            || "invalid profile identity or system".into(),
        )?;
        check(
            profile.kind != Kind::Project
                || (self.dotfiles.is_empty() && self.units.is_empty() && self.secrets.is_empty()),
            || "project profiles cannot manage dotfiles, units or secrets".into(),
        )?;
        check(lowercase_hex(&self.nixpkgs.rev, 40), || {
            "invalid nixpkgs revision".into()
        })?;
        set(&mut self.nixpkgs.permitted_insecure, "permitted_insecure")?;
        let mut overlays = BTreeSet::new();
        for overlay in &self.overlays {
            check(
                identifier(&overlay.id)
                    && lowercase_hex(&overlay.registry_rev, 40)
                    && lowercase_hex(&overlay.digest, 64)
                    && overlays.insert(overlay.id.as_str()),
                || format!("invalid or duplicate overlay {}", overlay.id),
            )?;
            check(
                overlay.visibility != Visibility::Private
                    || profile.store_backend == Backend::VugOwned,
                || "private overlays require vug-owned storage".into(),
            )?;
        }
        for (id, package) in &mut self.packages {
            check(
                identifier(id)
                    && !package.attr.is_empty()
                    && package.attr.iter().all(|part| !part.is_empty())
                    && !package.outputs.is_empty()
                    && package.outputs.iter().all(|out| output_name(out)),
                || format!("invalid package {id}"),
            )?;
            check(
                match (&package.overlay, &package.record, &package.version) {
                    (None, None, None) => true,
                    (Some(overlay), Some(record), Some(version)) => {
                        overlays.contains(overlay.as_str())
                            && crate::naming::model::valid_name(record)
                            && crate::naming::model::valid_version(version)
                    }
                    _ => false,
                },
                || format!("invalid overlay reference in {id}"),
            )?;
            set(&mut package.outputs, &format!("{id} outputs"))?;
            check(
                package
                    .plugins
                    .iter()
                    .all(|p| package.outputs.contains(&p.output) && relative(&p.path)),
                || format!("invalid plugin in {id}"),
            )?;
            set(&mut package.plugins, &format!("{id} plugins"))?;
        }
        let packages = &self.packages;
        let has_output = |id: &str, output: &str| {
            packages
                .get(id)
                .is_some_and(|p| p.outputs.iter().any(|o| o == output))
        };
        for (id, fhs) in &self.fhs_profiles {
            check(identifier(id) && !fhs.runtime_x86_64.is_empty(), || {
                format!("invalid FHS profile {id}")
            })?;
            let mut targets: Vec<&str> = Vec::new();
            for entry in &fhs.runtime_x86_64 {
                check(
                    relative(&entry.from)
                        && relative(&entry.to)
                        && entry.to.starts_with("usr/")
                        && has_output(&entry.package, &entry.output)
                        && !targets.iter().any(|to| overlaps(to, &entry.to)),
                    || format!("invalid or conflicting FHS mapping {}", entry.to),
                )?;
                targets.push(&entry.to);
            }
            check(targets.contains(&"usr/lib64/ld-linux-x86-64.so.2"), || {
                format!("FHS profile {id} has no x86_64 loader")
            })?;
        }
        let mut files: Vec<&str> = Vec::new();
        for (path, file) in &self.dotfiles {
            check(
                relative(path)
                    && relative(&file.source)
                    && !path.ends_with(".backup")
                    && ![
                        ".config/systemd/user",
                        ".local/state/vug",
                        ".local/share/vug",
                        ".config/vug",
                    ]
                    .iter()
                    .any(|p| overlaps(path, p))
                    && !files.iter().any(|p| overlaps(path, p)),
                || format!("invalid or conflicting dotfile {path}"),
            )?;
            files.push(path);
        }
        for (id, secret) in &self.secrets {
            check(
                identifier(id)
                    && relative(&secret.sops_file)
                    && (secret.sops_file.ends_with(".yaml") || secret.sops_file.ends_with(".yml"))
                    && !secret.key.is_empty()
                    && secret.key.iter().all(|k| !k.is_empty()),
                || format!("invalid secret {id}"),
            )?;
        }
        for (name, unit) in &mut self.units {
            check(
                unit_name(name)
                    && !name.starts_with("vug-credentials-")
                    && !name.starts_with("vug-login-")
                    && has_output(&unit.package, &unit.output)
                    && executable_and_args(&unit.executable, &unit.args)
                    && unit
                        .credentials
                        .iter()
                        .all(|c| self.secrets.contains_key(c))
                    && (unit.restart_policy != RestartPolicy::Reload
                        || unit.reload_executable.is_some())
                    && (unit.reload_executable.is_some() || unit.reload_args.is_empty())
                    && unit
                        .reload_executable
                        .as_ref()
                        .is_none_or(|p| executable_and_args(p, &unit.reload_args)),
                || format!("invalid unit {name}"),
            )?;
            set(&mut unit.credentials, &format!("{name} credentials"))?;
        }
        for (id, command) in &mut self.commands {
            check(
                identifier(id)
                    && match (
                        &command.package,
                        &command.output,
                        &command.executable,
                        &command.local_executable,
                        &command.sha256,
                    ) {
                        (Some(p), Some(o), Some(e), None, None) => {
                            has_output(p, o) && executable_and_args(e, &command.args)
                        }
                        (None, None, None, Some(e), Some(hash)) => {
                            executable_and_args(e, &command.args) && lowercase_hex(hash, 64)
                        }
                        _ => false,
                    },
                || format!("invalid command {id}"),
            )?;
            check(
                command
                    .fhs_profile
                    .as_ref()
                    .is_none_or(|f| self.fhs_profiles.contains_key(f))
                    && (command.bind.is_empty() || command.fhs_profile.is_some())
                    && command.bind.iter().all(|b| {
                        matches!(
                            b.as_str(),
                            "project-ro"
                                | "project-rw"
                                | "wayland"
                                | "x11"
                                | "dbus"
                                | "gpu"
                                | "host-tmp"
                                | "tmux"
                                | "ssh-agent"
                                | "docker"
                                | "nix-daemon"
                        )
                    })
                    && !["project-ro", "project-rw"]
                        .iter()
                        .all(|b| command.bind.iter().any(|v| v == b)),
                || format!("invalid FHS binding in command {id}"),
            )?;
            set(&mut command.bind, &format!("{id} bindings"))?;
        }
        if let Some(os) = &self.os {
            os.candidate.parse::<crate::nix_cache::StorePath>()?;
            check(
                os.postprocess
                    .as_deref()
                    .is_none_or(|p| p == "nixos-configuration:make-switch"),
                || "unknown OS postprocess recipe".into(),
            )?;
        }
        Ok(())
    }
}
