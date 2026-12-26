use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use vug::declaration::{Backend, RestartPolicy, VugOwner, timer_name, unit_name};

use crate::environment::files::{Leaf, Snapshot, snapshot};
use crate::environment::host::{self, UnitState};
use crate::environment::{Checked, E, Failure, Host};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedUnit {
    pub generation: u64,
    pub path: PathBuf,
    pub config: String,
    pub start: Vec<String>,
    pub reload: Vec<String>,
    #[serde(default)]
    pub credentials: Vec<String>,
    #[serde(default)]
    pub credential_unit: Option<CredentialUnit>,
    #[serde(default)]
    pub credential_digest: Option<String>,
    pub policy: RestartPolicy,
    pub protected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timer: Option<ManagedTimer>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedTimer {
    pub unit: String,
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialUnit {
    pub name: String,
    pub path: PathBuf,
    pub config: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnitAction {
    None,
    /// Change the definition without a job.
    Definition,
    /// Keep the active definition until a later apply.
    Deferred,
    Start,
    Stop,
    Restart,
    Reload,
}

impl UnitAction {
    /// The `systemctl` verb of an action that queues a job.
    pub fn job(self) -> Option<&'static str> {
        match self {
            Self::None | Self::Definition | Self::Deferred => None,
            Self::Start => Some("start"),
            Self::Stop => Some("stop"),
            Self::Restart => Some("restart"),
            Self::Reload => Some("reload"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Guard {
    Allowed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnitPlan {
    pub name: String,
    pub owner: VugOwner,
    pub action: UnitAction,
    pub protected: bool,
    pub guard: Guard,
    pub active_state: String,
    pub before: Snapshot,
    pub after: Leaf,
    pub invocation: String,
    #[serde(default)]
    pub credential_unit: Option<CredentialUnit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred_policy: Option<RestartPolicy>,
}

pub fn credential_unit_name(profile: &str, unit: &str) -> String {
    let name = vug::starlark::sha256(format!("{profile}/{unit}").as_bytes());
    format!("vug-credentials-{name}.service")
}

pub fn escaped(argument: &str) -> String {
    let mut result = String::from("\"");
    for c in argument.chars() {
        match c {
            '"' | '\\' => {
                result.push('\\');
                result.push(c);
            }
            '%' => {
                result.push(c);
                result.push(c);
            }
            c if c.is_ascii_control() => {
                let _ = write!(result, "\\x{:02x}", c as u32);
            }
            c => result.push(c),
        }
    }
    result.push('"');
    result
}

pub fn exec(values: &[String]) -> String {
    format!(
        ":{}",
        values
            .iter()
            .map(|v| escaped(v))
            .collect::<Vec<_>>()
            .join(" ")
    )
}

pub fn fixed_environment(host: &Host, config: &mut String) -> Result<(), E> {
    let state_home = host
        .state
        .parent()
        .ok_or_else(|| Failure::invalid("state directory has no XDG_STATE_HOME parent"))?;
    let data_home = host
        .store
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| Failure::invalid("store directory has no XDG_DATA_HOME parent"))?;
    for (key, path) in [
        ("HOME", host.home.as_path()),
        ("XDG_CONFIG_HOME", host.config.as_path()),
        ("XDG_STATE_HOME", state_home),
        ("XDG_DATA_HOME", data_home),
    ] {
        let setting = escaped(&format!("{key}={}", path.display()));
        writeln!(config, "Environment={setting}").unwrap();
    }
    Ok(())
}

fn split_unit_path(raw: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut current = String::new();
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.peek().copied() {
                Some(' ') | Some('\t') | Some('\\') => {
                    current.push(chars.next().unwrap());
                }
                _ => current.push(c),
            }
        } else if c.is_ascii_whitespace() {
            if !current.is_empty() {
                result.push(std::mem::take(&mut current));
            }
        } else {
            current.push(c);
        }
    }
    if !current.is_empty() {
        result.push(current);
    }
    result
}

pub fn build(host: &Host, checked: &Checked, n: u64) -> Result<BTreeMap<String, ManagedUnit>, E> {
    let declaration = &checked.declaration;
    let dir = host.generation(&declaration.profile.id, n)?;
    let mut result = BTreeMap::new();
    for (name, unit) in &declaration.units {
        let output = checked.lock.output(&unit.package, &unit.output);
        let entry = |file: &str, args: &[String]| -> Vec<String> {
            std::iter::once(format!("{output}/{file}"))
                .chain(args.iter().cloned())
                .collect()
        };
        let start = entry(&unit.executable, &unit.args);
        let mut reload = unit
            .reload_executable
            .as_ref()
            .map(|p| entry(p, &unit.reload_args))
            .unwrap_or_default();
        let signal_command = unit.reload_signal.map(|signal| {
            let vug = &checked.lock.runtime["vug"];
            reload = vec![
                format!("{}/{}", vug.store_path, vug.executable),
                "internal".into(),
                "signal".into(),
                "--signal".into(),
                signal.name().into(),
                "--unit".into(),
                name.clone(),
                "--pid".into(),
                "${MAINPID}".into(),
            ];
            // systemd expands `${MAINPID}` into exactly one argument, so this
            // command is written without the `:` prefix `exec` adds.
            reload
                .iter()
                .map(|v| escaped(v))
                .collect::<Vec<_>>()
                .join(" ")
        });
        let credential_unit = if unit.credentials.is_empty() {
            None
        } else {
            Some(crate::environment::credentials::definition(
                host, checked, n, name,
            )?)
        };
        let credential_digest = credential_unit
            .as_ref()
            .map(|_| crate::environment::credentials::fingerprint(checked, &unit.credentials))
            .transpose()?;
        let mut config = String::new();
        if let Some(support) = &credential_unit {
            writeln!(
                config,
                "[Unit]\nRequires={}\nAfter={}",
                support.name, support.name
            )
            .unwrap();
        }
        writeln!(config, "[Service]\nType=exec\nExecStart={}", exec(&start)).unwrap();
        for id in &unit.credentials {
            let scope = crate::environment::credentials::scope(&declaration.profile.id, n);
            writeln!(
                config,
                "LoadCredential={id}:%t/vug/credentials/{scope}/{id}"
            )
            .unwrap();
        }
        if declaration.profile.store_backend == Backend::VugOwned {
            let mut paths = vec![output];
            if signal_command.is_some() {
                paths.push(&checked.lock.runtime["vug"].store_path);
            }
            bind_outputs(host, checked, paths, &mut config)?;
        }
        if let Some(command) = signal_command {
            writeln!(config, "ExecReload={command}").unwrap();
        } else if !reload.is_empty() {
            writeln!(config, "ExecReload={}", exec(&reload)).unwrap();
        }
        result.insert(
            name.clone(),
            ManagedUnit {
                generation: n,
                path: dir.join("units").join(name),
                config,
                start,
                reload,
                credentials: unit.credentials.clone(),
                credential_unit,
                credential_digest,
                policy: unit.restart_policy,
                protected: unit.protected,
                timer: None,
            },
        );
    }
    for (name, timer) in &declaration.timers {
        let mut config = format!(
            "[Timer]\nUnit={}\nPersistent={}\n",
            timer.unit, timer.persistent
        );
        for (key, schedule) in [
            ("OnCalendar", &timer.on_calendar),
            ("OnBootSec", &timer.on_boot_sec),
            ("OnUnitActiveSec", &timer.on_unit_active_sec),
        ] {
            if let Some(schedule) = schedule {
                writeln!(config, "{key}={}", schedule.replace('%', "%%")).unwrap();
            }
        }
        result.insert(
            name.clone(),
            ManagedUnit {
                generation: n,
                path: dir.join("units").join(name),
                config,
                start: vec![],
                reload: vec![],
                credentials: vec![],
                credential_unit: None,
                credential_digest: None,
                policy: RestartPolicy::Restart,
                protected: false,
                timer: Some(ManagedTimer {
                    unit: timer.unit.clone(),
                    enabled: timer.enabled,
                }),
            },
        );
    }
    Ok(result)
}

pub fn bind_outputs<'a>(
    host: &Host,
    checked: &'a Checked,
    mut pending: Vec<&'a str>,
    config: &mut String,
) -> Result<(), E> {
    writeln!(config, "PrivateUsers=yes").unwrap();
    let mut paths = BTreeSet::new();
    while let Some(path) = pending.pop() {
        if paths.insert(path) {
            pending.extend(
                checked.lock.closure[path]
                    .references
                    .iter()
                    .map(String::as_str),
            );
        }
    }
    for path in paths {
        let physical = host.store.join(Path::new(path).file_name().unwrap());
        let physical = physical
            .to_str()
            .filter(|p| !p.contains(':'))
            .ok_or_else(|| Failure::invalid("unsupported systemd bind source path"))?;
        writeln!(
            config,
            "BindReadOnlyPaths={}:{}",
            escaped(physical),
            escaped(path)
        )
        .unwrap();
    }
    Ok(())
}

pub type Planned = (
    Vec<UnitPlan>,
    BTreeMap<String, ManagedUnit>,
    BTreeMap<String, Value>,
);

pub fn plan(
    host: &Host,
    trust: &crate::environment::lock::Trust,
    manifest: Option<&crate::environment::Manifest>,
    desired: BTreeMap<String, ManagedUnit>,
    allow: &BTreeSet<String>,
    promote: &BTreeSet<String>,
    (rollback, dotfiles_changed): (bool, bool),
) -> Result<Planned, E> {
    let empty = BTreeMap::new();
    let previous = manifest.map_or(&empty, |m| &m.units);
    let names = previous
        .keys()
        .chain(desired.keys())
        .collect::<BTreeSet<_>>();
    if names.is_empty() && allow.is_empty() {
        return Ok((vec![], BTreeMap::new(), BTreeMap::new()));
    }
    let paths = host::systemctl(&["show", "--property=UnitPath", "--value"])?;
    let managed = host.unit_dir();
    let root = std::fs::canonicalize(host.unit_root())
        .map_err(|error| Failure::invalid(format!("{}: {error}", host.unit_root().display())))?;
    let matches_managed = |entry: &str| {
        Path::new(entry) == managed
            || entry
                .strip_suffix(&host.units.path)
                .and_then(|prefix| prefix.strip_suffix('/'))
                .filter(|prefix| !prefix.is_empty())
                .and_then(|prefix| std::fs::canonicalize(prefix).ok())
                .is_some_and(|canon| canon == root)
    };
    if !split_unit_path(&paths)
        .iter()
        .any(|entry| matches_managed(entry))
    {
        return Err(Failure::invalid(format!(
            "systemd user unit path does not include the managed directory {}",
            managed.display()
        )));
    }
    let guarded = protected_units(
        trust,
        previous
            .iter()
            .chain(&desired)
            .filter(|(_, unit)| unit.protected)
            .map(|(name, _)| name.as_str())
            .chain(manifest.into_iter().flat_map(|m| {
                m.declaration
                    .units
                    .iter()
                    .filter(|(_, unit)| unit.protected)
                    .map(|(name, _)| name.as_str())
            })),
    );
    for name in allow {
        if !(unit_name(name) || timer_name(name)) || !names.contains(name) {
            return Err(Failure::invalid(
                "protected override must name a directly managed vug unit",
            ));
        }
    }
    let mut links = BTreeMap::new();
    let mut plans = Vec::new();
    let mut seen = BTreeMap::new();
    for name in names {
        let prior = previous.get(name);
        let next = desired.get(name);
        let before = snapshot(host.unit_root(), &host.unit_path(name))?;
        let prior_path = prior.map(|p| p.path.as_path());
        let owner = before.leaf.owner(prior_path);
        if before.backup
            || (prior.is_some() && owner != "vug")
            || !matches!(owner, "unowned" | "vug")
        {
            return Err(Failure::collision(&host.unit_path(name), owner));
        }
        let state = UnitState::fetch(name)?;
        if prior.is_none() && state.get("LoadState") != "not-found" {
            return Err(Failure::collision(name, unit_owner(&state)));
        }
        if prior.is_some() && !matches!(state.get("LoadState"), "loaded" | "not-found")
            || !state.get("DropInPaths").is_empty()
            || state.get("NeedDaemonReload") == "yes"
            || state
                .get("Names")
                .split_ascii_whitespace()
                .any(|n| n != name)
        {
            return Err(Failure::collision(name, "unknown"));
        }
        if prior.is_some() && state.get("LoadState") == "loaded" {
            let fragment = Path::new(state.get("FragmentPath"));
            if fragment != host.unit_file(name) && Some(fragment) != prior_path {
                return Err(Failure::collision(name, unit_owner(&state)));
            }
        }
        let active = state.active()?;
        let policy = if rollback || promote.contains(name) {
            RestartPolicy::Restart
        } else {
            next.or(prior).unwrap().policy
        };
        let definition_changed = match (prior, next) {
            (Some(a), Some(b)) => !same_definition(a, b) || (rollback && a.path != b.path),
            (None, None) => false,
            _ => true,
        };
        let changed = definition_changed
            || (dotfiles_changed
                && active
                && policy == RestartPolicy::Reload
                && prior.is_some()
                && next.is_some());
        let previously_protected = prior.is_some_and(|p| p.protected)
            || manifest
                .and_then(|m| m.declaration.units.get(name))
                .is_some_and(|u| u.protected);
        let protected = name == "tmux-server.service"
            || trust.protected_units.binary_search(name).is_ok()
            || previously_protected
            || next.is_some_and(|p| p.protected);
        let clears_protection = (promote.is_empty() || promote.contains(name))
            && previously_protected
            && next.is_some_and(|p| !p.protected);
        if (changed || clears_protection) && protected && !allow.contains(name) {
            return Err(Failure::invalid(format!("protected unit denied: {name}")));
        }
        let mut action = UnitAction::None;
        let mut applied = next.cloned();
        if changed {
            if timer_name(name) {
                let timer = next.and_then(|unit| unit.timer.as_ref());
                if timer.is_some_and(|t| t.enabled && guarded.contains(&t.unit)) {
                    return Err(Failure::invalid(format!(
                        "{name} triggers a protected service"
                    )));
                }
                action = match (timer.is_some_and(|t| t.enabled), active) {
                    (true, true) => UnitAction::Restart,
                    (true, false) => UnitAction::Start,
                    (false, true) => UnitAction::Stop,
                    (false, false) => UnitAction::Definition,
                };
            } else if matches!(policy, RestartPolicy::Manual | RestartPolicy::NextLogin) {
                action = UnitAction::Deferred;
                applied = prior.cloned();
            } else {
                action = match (policy, prior, next, active) {
                    (RestartPolicy::Restart, None, Some(_), _) => UnitAction::Start,
                    (RestartPolicy::Restart, Some(_), None, true) => UnitAction::Stop,
                    (RestartPolicy::Restart, Some(_), Some(_), true) => UnitAction::Restart,
                    (RestartPolicy::Reload, Some(a), Some(b), true)
                        if a.start == b.start
                            && a.credential_digest == b.credential_digest
                            && !a.reload.is_empty()
                            && !b.reload.is_empty()
                            && state.get("CanReload") == "yes" =>
                    {
                        UnitAction::Reload
                    }
                    (RestartPolicy::Reload, _, _, true) => {
                        return Err(Failure::invalid(format!("cannot safely reload {name}")));
                    }
                    _ => UnitAction::Definition,
                };
            }
        }
        if !definition_changed
            && let Some(prior) = prior
            && let Some(applied) = applied.as_mut()
        {
            applied.path = prior.path.clone();
            applied.generation = prior.generation;
            applied.credential_unit = prior.credential_unit.clone();
            applied.config.clone_from(&prior.config);
        }
        if let Some(job) = action.job() {
            if !state.get("Job").is_empty() && state.get("Job") != "0" {
                return Err(Failure::invalid(format!("pending job for {name}")));
            }
            related(
                &state,
                name,
                job,
                &guarded,
                prior
                    .and_then(|u| u.credential_unit.as_ref())
                    .map(|unit| (host, unit)),
                &mut seen,
                &UnitState::fetch,
            )?;
        }
        let observe_activity = action.job().is_some();
        let fields = unit_fields(&state, observe_activity);
        seen.insert(name.clone(), fields);
        let after = applied
            .as_ref()
            .map_or(Leaf::Missing, |unit| Leaf::Symlink(unit.path.clone()));
        let credential_unit = applied.as_ref().and_then(|u| u.credential_unit.clone());
        if let Some(unit) = applied {
            links.insert(name.clone(), unit);
        }
        plans.push(UnitPlan {
            name: name.clone(),
            owner: VugOwner::Vug,
            action,
            protected,
            guard: Guard::Allowed,
            active_state: if observe_activity {
                state.get("ActiveState").into()
            } else {
                String::new()
            },
            before,
            after,
            invocation: if observe_activity {
                state.get("InvocationID").into()
            } else {
                String::new()
            },
            credential_unit,
            deferred_policy: (action == UnitAction::Deferred).then_some(policy),
        });
    }
    for name in names_for_credentials(previous, &links) {
        let helper = |units: &BTreeMap<String, ManagedUnit>| {
            units.get(&name).and_then(|u| u.credential_unit.clone())
        };
        let prior = helper(previous);
        let target = helper(&links);
        let support_name = target.as_ref().or(prior.as_ref()).unwrap().name.clone();
        if trust.protected_units.binary_search(&support_name).is_ok() {
            return Err(Failure::invalid(format!(
                "credential preparation unit is protected: {support_name}"
            )));
        }
        let before = snapshot(host.unit_root(), &host.unit_path(&support_name))?;
        let owner = before.leaf.owner(prior.as_ref().map(|p| p.path.as_path()));
        if before.backup
            || (prior.is_some() && owner != "vug")
            || !matches!(owner, "unowned" | "vug")
        {
            return Err(Failure::collision(&host.unit_path(&support_name), owner));
        }
        let state = UnitState::fetch(&support_name)?;
        if let Some(prior) = &prior {
            check_credential_unit(host, &state, prior)?;
        } else if state.get("LoadState") != "not-found" {
            return Err(Failure::collision(&support_name, unit_owner(&state)));
        }
        if !matches!(state.get("Job"), "" | "0") || state.active()? {
            return Err(Failure::preconditions(
                "credential preparation unit is busy",
            ));
        }
        seen.insert(support_name.clone(), unit_fields(&state, true));
        let after = target.map_or(Leaf::Missing, |unit| Leaf::Symlink(unit.path));
        plans.push(UnitPlan {
            name: support_name,
            owner: VugOwner::Vug,
            action: if before.leaf == after {
                UnitAction::None
            } else {
                UnitAction::Definition
            },
            protected: false,
            guard: Guard::Allowed,
            active_state: state.get("ActiveState").into(),
            before,
            after,
            invocation: state.get("InvocationID").into(),
            credential_unit: None,
            deferred_policy: None,
        });
    }
    Ok((plans, links, seen))
}

fn names_for_credentials(
    previous: &BTreeMap<String, ManagedUnit>,
    next: &BTreeMap<String, ManagedUnit>,
) -> BTreeSet<String> {
    previous
        .iter()
        .chain(next)
        .filter(|(_, unit)| unit.credential_unit.is_some())
        .map(|(name, _)| name.clone())
        .collect()
}

fn same_definition(a: &ManagedUnit, b: &ManagedUnit) -> bool {
    a.timer == b.timer
        && a.credential_digest == b.credential_digest
        && a.config
            .lines()
            .filter(|l| !l.starts_with("LoadCredential="))
            .eq(b
                .config
                .lines()
                .filter(|l| !l.starts_with("LoadCredential=")))
}

fn check_credential_unit(
    host: &Host,
    state: &UnitState,
    support: &CredentialUnit,
) -> Result<(), E> {
    let fragment = Path::new(state.get("FragmentPath"));
    if state.get("LoadState") != "loaded"
        || (fragment != support.path && fragment != host.unit_file(&support.name))
        || !state.get("DropInPaths").is_empty()
        || state.get("NeedDaemonReload") == "yes"
        || state
            .get("Names")
            .split_ascii_whitespace()
            .any(|n| n != support.name)
    {
        return Err(Failure::collision(&support.name, "unknown"));
    }
    Ok(())
}

fn unit_fields(state: &UnitState, activity: bool) -> Value {
    let mut fields = state.fields.clone();
    if !activity {
        for key in ["ActiveState", "InvocationID", "Job"] {
            fields.remove(key);
        }
    }
    json!({"definition":fields, "owner":unit_owner(state)})
}

/// Relations along which a job on one unit can reach another unit.
const COUPLING: [&str; 13] = [
    "PartOf",
    "ConsistsOf",
    "BindsTo",
    "BoundBy",
    "Requires",
    "RequiredBy",
    "Wants",
    "Conflicts",
    "ConflictedBy",
    "Triggers",
    "TriggeredBy",
    "PropagatesStopTo",
    "PropagatesReloadTo",
];
const MAX_RELATED: usize = 256;
/// The dependency fields a unit's own definition sets; the reverse fields
/// also change when other units (such as a worker) join a dependency.
const FORWARD: [&str; 8] = [
    "PartOf",
    "BindsTo",
    "Requires",
    "Wants",
    "Conflicts",
    "Triggers",
    "PropagatesStopTo",
    "PropagatesReloadTo",
];

/// The dependency fields other units set on this one.
const REVERSE: [&str; 6] = [
    "ConsistsOf",
    "BoundBy",
    "RequiredBy",
    "WantedBy",
    "ConflictedBy",
    "TriggeredBy",
];

fn related_fields(state: &UnitState, fields: &[&str], followed: bool) -> Value {
    // The members of a grouping unit that no job reaches (such as a worker
    // joining app.slice) are not in scope.
    let activity = if followed {
        &["ActiveState", "InvocationID"][..]
    } else {
        &[][..]
    };
    let definition = [
        "Id",
        "Names",
        "LoadState",
        "FragmentPath",
        "SourcePath",
        "DropInPaths",
        "NeedDaemonReload",
    ]
    .map(|key| (key, state.get(key).to_owned()))
    .into_iter()
    .chain(activity.iter().map(|&key| (key, state.get(key).to_owned())))
    .chain(FORWARD.iter().chain(fields).map(|&key| {
        let names = state
            .get(key)
            .split_ascii_whitespace()
            .filter(|n| !n.starts_with("vug-apply-"))
            .collect::<Vec<_>>()
            .join(" ");
        (key, names)
    }))
    .collect::<BTreeMap<_, _>>();
    json!({"definition":definition, "owner":unit_owner(state)})
}

fn unit_owner(state: &UnitState) -> &'static str {
    let p = state.get("FragmentPath");
    if p.contains("-home-manager-") {
        "home-manager"
    } else if p.starts_with("/etc/")
        || p.starts_with("/run/current-system/")
        || p.starts_with("/nix/store/")
    {
        "nixos"
    } else if p.is_empty() {
        "unknown"
    } else {
        "unmanaged"
    }
}

fn related(
    state: &UnitState,
    name: &str,
    action: &str,
    protected: &BTreeSet<String>,
    support: Option<(&Host, &CredentialUnit)>,
    seen: &mut BTreeMap<String, Value>,
    fetch: &dyn Fn(&str) -> Result<UnitState, E>,
) -> Result<(), E> {
    if !state.get("Conflicts").is_empty() || !state.get("ConflictedBy").is_empty() {
        let conflicts = state
            .get("Conflicts")
            .split_ascii_whitespace()
            .chain(state.get("ConflictedBy").split_ascii_whitespace())
            .filter(|name| *name != "shutdown.target");
        for target in conflicts {
            if fetch(target)?.active()? {
                return Err(Failure::invalid(format!(
                    "{action} for {name} would affect {target}"
                )));
            }
        }
    }
    let propagates = if action == "reload" {
        &["PropagatesReloadTo"][..]
    } else {
        &[
            "ConsistsOf",
            "BoundBy",
            "RequiredBy",
            "PropagatesStopTo",
            "Triggers",
        ][..]
    };
    if let Some(target) = propagates
        .iter()
        .filter(|&&field| field != "Triggers" || !timer_name(name))
        .flat_map(|f| state.get(f).split_ascii_whitespace())
        .next()
    {
        return Err(Failure::invalid(format!(
            "{action} for {name} may propagate to {target}"
        )));
    }
    let mut queue = VecDeque::new();
    for field in COUPLING.iter().chain(&["WantedBy", "Names"]) {
        for target in state.get(field).split_ascii_whitespace() {
            if target != name {
                let job = Reach::of(action).along(field).unwrap_or(Reach::Coupled);
                queue.push_back((target.to_owned(), job, true));
            }
        }
    }
    let mut units = BTreeSet::from([name.to_owned()]);
    let mut expanded = BTreeSet::new();
    let mut states = BTreeMap::new();
    while let Some((target, reached, first)) = queue.pop_front() {
        if target == "shutdown.target" || target == name {
            continue;
        }
        let group = target.ends_with(".target") || target.ends_with(".slice");
        let key = (target.clone(), if group { reached } else { Reach::Coupled });
        if expanded.contains(&key) {
            continue;
        }
        if units.insert(target.clone()) && units.len() > MAX_RELATED {
            return Err(Failure::invalid(format!(
                "{name} is coupled to more than {MAX_RELATED} units"
            )));
        }
        if target.starts_with("vug-apply-") {
            // A worker that only shares a dependency with this unit is outside its scope.
            if !first {
                continue;
            }
            return Err(Failure::invalid(format!(
                "{name} explicitly references a transient worker"
            )));
        }
        if !states.contains_key(&target) {
            states.insert(target.clone(), fetch(&target)?);
        }
        let dependency = &states[&target];
        if let Some((host, support)) = support.filter(|(_, unit)| unit.name == target) {
            check_credential_unit(host, dependency, support)?;
            seen.entry(target)
                .or_insert_with(|| unit_fields(dependency, false));
            expanded.insert(key);
            continue;
        }
        let observer = format!(" {target} ");
        if first
            && ["Requires", "Wants", "BindsTo"]
                .iter()
                .any(|k| format!(" {} ", state.get(k)).contains(&observer))
            && !dependency.active()?
        {
            return Err(Failure::invalid(format!(
                "{name} would start dependency {target}"
            )));
        }
        // A protected unit may be reached under any of its names.
        if let Some(alias) = std::iter::once(target.as_str())
            .chain(std::iter::once(dependency.get("Id")))
            .chain(dependency.get("Names").split_ascii_whitespace())
            .find(|alias| protected.contains(*alias))
        {
            return Err(Failure::invalid(format!(
                "{name} is coupled to protected unit {alias}"
            )));
        }
        // Targets and slices group unrelated units, so only the jobs systemd
        // propagates through them are followed, whether or not the group is
        // active: a start pulls in its dependencies and stops its conflicts
        // (but not its members, such as the other units in app.slice), a stop
        // reaches the units bound to it, a restart does both, and a reload
        // follows PropagatesReloadTo. Any other unit is followed along every
        // coupling.
        let fields = COUPLING
            .iter()
            .filter_map(|&field| match (group, reached) {
                (true, Reach::Coupled) => None,
                (true, job) => job.along(field).map(|next| (field, next)),
                (false, _) => Some((field, Reach::Coupled.along(field).unwrap_or(Reach::Coupled))),
            })
            .collect::<Vec<_>>();
        for (field, job) in &fields {
            for next in dependency.get(field).split_ascii_whitespace() {
                queue.push_back((next.to_owned(), *job, false));
            }
        }
        // A group's snapshot covers only the reverse relations followed by
        // the jobs that reach it. Merge the fields observed by each job.
        let followed = !fields.is_empty();
        let reverse = REVERSE
            .iter()
            .copied()
            .filter(|field| followed && (!group || fields.iter().any(|(f, _)| f == field)))
            .collect::<Vec<_>>();
        let snapshot = related_fields(dependency, &reverse, followed);
        seen.entry(target)
            .and_modify(|old| {
                if followed {
                    old["definition"]
                        .as_object_mut()
                        .unwrap()
                        .extend(snapshot["definition"].as_object().unwrap().clone());
                }
            })
            .or_insert(snapshot);
        expanded.insert(key);
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reach {
    /// Coupled without a known job: every job the coupling can carry.
    Coupled,
    Start,
    Stop,
    Restart,
    Reload,
}

const START_SIDE: [&str; 4] = ["Requires", "BindsTo", "Wants", "Triggers"];
const CONFLICT_SIDE: [&str; 2] = ["Conflicts", "ConflictedBy"];
const STOP_SIDE: [&str; 4] = ["ConsistsOf", "BoundBy", "RequiredBy", "PropagatesStopTo"];

impl Reach {
    fn of(action: &str) -> Self {
        match action {
            "start" => Self::Start,
            "stop" => Self::Stop,
            "restart" => Self::Restart,
            "reload" => Self::Reload,
            _ => Self::Coupled,
        }
    }

    /// The job systemd queues on the unit `field` names when this unit gets
    /// `self`, before it prunes redundant jobs: a start or restart pulls in
    /// the start side and stops conflicts, a stop or restart propagates along
    /// the stop side, and a reload along `PropagatesReloadTo`.
    fn along(self, field: &str) -> Option<Self> {
        let starts = matches!(self, Self::Start | Self::Restart | Self::Coupled);
        if START_SIDE.contains(&field) {
            starts.then_some(Self::Start)
        } else if CONFLICT_SIDE.contains(&field) {
            starts.then_some(Self::Stop)
        } else if STOP_SIDE.contains(&field) {
            match self {
                Self::Stop => Some(Self::Stop),
                Self::Restart | Self::Coupled => Some(Self::Restart),
                _ => None,
            }
        } else if field == "PropagatesReloadTo" {
            matches!(self, Self::Reload | Self::Coupled).then_some(Self::Reload)
        } else {
            None
        }
    }
}

/// The units no job may reach: the trust list, the default tmux server, and
/// every unit a current or candidate generation declares `protected = true`.
pub fn protected_units<'a>(
    trust: &'a crate::environment::lock::Trust,
    generation: impl IntoIterator<Item = &'a str>,
) -> BTreeSet<String> {
    trust
        .protected_units
        .iter()
        .map(String::as_str)
        .chain(["tmux-server.service"])
        .chain(generation)
        .map(str::to_owned)
        .collect()
}

pub fn run_job(host_state: &Host, plan: &UnitPlan, protected: &BTreeSet<String>) -> Result<(), E> {
    if let Some(job) = plan.action.job() {
        let state = UnitState::fetch(&plan.name)?;
        if state.get("ActiveState") != plan.active_state
            || state.get("InvocationID") != plan.invocation
            || state.get("NeedDaemonReload") == "yes"
            || !matches!(state.get("Job"), "" | "0")
            || !state.get("DropInPaths").is_empty()
            || state
                .get("Names")
                .split_ascii_whitespace()
                .any(|n| n != plan.name)
        {
            return Err(Failure::io(
                "external unit activity or definition changed before the job",
            ));
        }
        if let Leaf::Symlink(ref next) = plan.after {
            let fragment = Path::new(state.get("FragmentPath"));
            if state.get("LoadState") != "loaded"
                || (fragment != next && fragment != host_state.unit_file(&plan.name))
            {
                return Err(Failure::io("systemd did not load the planned managed unit"));
            }
        } else if !state.get("FragmentPath").is_empty() {
            return Err(Failure::io(
                "another unit definition took over the removed unit",
            ));
        }
        related(
            &state,
            &plan.name,
            job,
            protected,
            plan.credential_unit.as_ref().map(|unit| (host_state, unit)),
            &mut BTreeMap::new(),
            &UnitState::fetch,
        )?;
        host::systemctl(&["--job-mode=fail", job, "--", &plan.name])
            .map_err(|error| Failure::unit_job(error.message))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(fields: &[(&str, &str)]) -> UnitState {
        let mut map: BTreeMap<String, String> =
            [("LoadState", "loaded"), ("ActiveState", "active")]
                .into_iter()
                .chain(fields.iter().copied())
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect();
        map.entry("Id".to_owned()).or_default();
        UnitState { fields: map }
    }

    fn trust(protected: &[&str]) -> crate::environment::lock::Trust {
        toml::from_str(&format!(
            "schema_version = 1\nlock_keys = {{}}\nsubstituters = {{}}\nprotected_units = {protected:?}\n"
        ))
        .unwrap()
    }

    fn check(
        graph: &BTreeMap<&str, UnitState>,
        root: &str,
        protected: &[&str],
    ) -> Result<BTreeMap<String, Value>, E> {
        let mut seen = BTreeMap::new();
        let fetch = |name: &str| {
            graph
                .get(name)
                .cloned()
                .ok_or_else(|| Failure::io(format!("no unit {name}")))
        };
        related(
            &graph[root],
            root,
            "restart",
            &protected_units(&trust(protected), []),
            None,
            &mut seen,
            &fetch,
        )?;
        Ok(seen)
    }

    #[test]
    fn protected_unit_reached_through_several_hops_is_rejected() {
        let graph = BTreeMap::from([
            ("app.service", unit(&[("Wants", "a.service")])),
            (
                "a.service",
                unit(&[("BindsTo", "b.service"), ("Requires", "app.service")]),
            ),
            ("b.service", unit(&[("PartOf", "screen.service")])),
            ("screen.service", unit(&[])),
        ]);
        let error = check(&graph, "app.service", &["screen.service"]).unwrap_err();
        assert!(
            error.message.contains("protected unit screen.service"),
            "{}",
            error.message
        );
        assert!(check(&graph, "app.service", &[]).is_ok());
    }

    #[test]
    fn dependency_cycles_terminate_and_are_recorded() {
        let graph = BTreeMap::from([
            ("app.service", unit(&[("Wants", "a.service")])),
            ("a.service", unit(&[("Requires", "b.service")])),
            (
                "b.service",
                unit(&[("Requires", "a.service"), ("Conflicts", "app.service")]),
            ),
        ]);
        let seen = check(&graph, "app.service", &[]).unwrap();
        assert_eq!(seen.keys().collect::<Vec<_>>(), ["a.service", "b.service"]);
        assert_eq!(seen["b.service"]["definition"]["Requires"], "a.service");
    }

    #[test]
    fn targets_and_slices_are_traversed_only_along_propagated_jobs() {
        let graph = BTreeMap::from([
            (
                "app.service",
                unit(&[("WantedBy", "default.target"), ("Requires", "app.slice")]),
            ),
            (
                "default.target",
                unit(&[("Wants", "tmux-server.service app.service")]),
            ),
            (
                "app.slice",
                unit(&[("RequiredBy", "tmux-server.service app.service")]),
            ),
            ("tmux-server.service", unit(&[])),
        ]);
        assert!(check(&graph, "app.service", &[]).is_ok());
        let graph = BTreeMap::from([
            ("app.service", unit(&[("PartOf", "session.target")])),
            ("session.target", unit(&[])),
        ]);
        let error = check(&graph, "app.service", &["session.target"]).unwrap_err();
        assert!(error.message.contains("session.target"));
    }

    #[test]
    fn starting_an_inactive_target_reaches_its_conflicts() {
        let graph = BTreeMap::from([
            ("app.service", unit(&[("Wants", "helper.service")])),
            ("helper.service", unit(&[("Requires", "mode.target")])),
            (
                "mode.target",
                unit(&[("ActiveState", "inactive"), ("Conflicts", "screen.service")]),
            ),
            ("screen.service", unit(&[])),
        ]);
        let error = check(&graph, "app.service", &["screen.service"]).unwrap_err();
        assert!(error.message.contains("protected unit screen.service"));
        assert!(check(&graph, "app.service", &[]).is_ok());
    }

    #[test]
    fn stopping_a_slice_reaches_its_members() {
        let graph = BTreeMap::from([
            ("app.service", unit(&[("Wants", "helper.service")])),
            (
                "helper.service",
                unit(&[("PropagatesStopTo", "work.slice")]),
            ),
            ("work.slice", unit(&[("RequiredBy", "tmux-server.service")])),
            ("tmux-server.service", unit(&[])),
        ]);
        let error = check(&graph, "app.service", &[]).unwrap_err();
        assert!(error.message.contains("protected unit tmux-server.service"));
        let graph = BTreeMap::from([
            ("app.service", unit(&[("Wants", "helper.service")])),
            (
                "helper.service",
                unit(&[("PropagatesStopTo", "work.slice")]),
            ),
            ("work.slice", unit(&[("RequiredBy", "other.service")])),
            ("other.service", unit(&[])),
        ]);
        let seen = check(&graph, "app.service", &[]).unwrap();
        assert_eq!(
            seen["work.slice"]["definition"]["RequiredBy"],
            "other.service"
        );
    }

    #[test]
    fn generation_protected_units_guard_related_jobs() {
        let graph = BTreeMap::from([
            ("app.service", unit(&[("BindsTo", "db.service")])),
            ("db.service", unit(&[])),
        ]);
        let fetch = |name: &str| {
            graph
                .get(name)
                .cloned()
                .ok_or_else(|| Failure::io(format!("no unit {name}")))
        };
        let guarded = protected_units(&trust(&[]), ["db.service"]);
        let error = related(
            &graph["app.service"],
            "app.service",
            "restart",
            &guarded,
            None,
            &mut BTreeMap::new(),
            &fetch,
        )
        .unwrap_err();
        assert!(error.message.contains("protected unit db.service"));
        assert!(check(&graph, "app.service", &[]).is_ok());
    }

    fn check_action(
        graph: &BTreeMap<&str, UnitState>,
        action: &str,
        protected: &[&str],
    ) -> Result<BTreeMap<String, Value>, E> {
        let mut seen = BTreeMap::new();
        let fetch = |name: &str| {
            graph
                .get(name)
                .cloned()
                .ok_or_else(|| Failure::io(format!("no unit {name}")))
        };
        related(
            &graph["app.service"],
            "app.service",
            action,
            &protected_units(&trust(protected), []),
            None,
            &mut seen,
            &fetch,
        )?;
        Ok(seen)
    }

    #[test]
    fn starting_an_active_target_reaches_its_conflicts() {
        let graph = BTreeMap::from([
            ("app.service", unit(&[("Wants", "helper.service")])),
            ("helper.service", unit(&[("Requires", "mode.target")])),
            ("mode.target", unit(&[("Conflicts", "screen.service")])),
            ("screen.service", unit(&[])),
        ]);
        for action in ["start", "restart"] {
            let error = check_action(&graph, action, &["screen.service"]).unwrap_err();
            assert!(error.message.contains("protected unit screen.service"));
        }
        assert!(check_action(&graph, "start", &[]).is_ok());
    }

    #[test]
    fn a_propagated_restart_reaches_the_start_side() {
        let graph = BTreeMap::from([
            ("app.service", unit(&[("Wants", "helper.service")])),
            ("helper.service", unit(&[("RequiredBy", "session.target")])),
            ("session.target", unit(&[("Requires", "screen.service")])),
            ("screen.service", unit(&[])),
        ]);
        let error = check_action(&graph, "start", &["screen.service"]).unwrap_err();
        assert!(error.message.contains("protected unit screen.service"));
        let seen = check_action(&graph, "start", &[]).unwrap();
        assert_eq!(
            seen["session.target"]["definition"]["Requires"],
            "screen.service"
        );
        assert_eq!(
            seen["session.target"]["definition"]["ActiveState"],
            "active"
        );
    }

    #[test]
    fn a_propagated_reload_follows_groups() {
        let graph = BTreeMap::from([
            ("app.service", unit(&[("Wants", "helper.service")])),
            (
                "helper.service",
                unit(&[("PropagatesReloadTo", "web.target")]),
            ),
            (
                "web.target",
                unit(&[("PropagatesReloadTo", "screen.service")]),
            ),
            ("screen.service", unit(&[])),
        ]);
        let error = check_action(&graph, "start", &["screen.service"]).unwrap_err();
        assert!(error.message.contains("protected unit screen.service"));
    }

    #[test]
    fn an_active_slice_does_not_reach_its_other_members() {
        let graph = BTreeMap::from([
            ("app.service", unit(&[("Requires", "app.slice")])),
            (
                "app.slice",
                unit(&[
                    ("ConsistsOf", "tmux-server.service app.service"),
                    ("RequiredBy", "tmux-server.service app.service"),
                    ("Wants", "-.slice"),
                ]),
            ),
            ("-.slice", unit(&[])),
            ("tmux-server.service", unit(&[])),
        ]);
        for action in ["start", "stop", "restart"] {
            assert!(check_action(&graph, action, &[]).is_ok(), "{action}");
        }
    }

    #[test]
    fn a_protected_unit_reached_through_an_alias_is_rejected() {
        let graph = BTreeMap::from([
            ("app.service", unit(&[("Wants", "display.service")])),
            (
                "display.service",
                unit(&[
                    ("Id", "screen.service"),
                    ("Names", "display.service screen.service"),
                ]),
            ),
        ]);
        let error = check_action(&graph, "start", &["screen.service"]).unwrap_err();
        assert!(error.message.contains("protected unit screen.service"));
        assert!(check_action(&graph, "start", &[]).is_ok());
    }

    #[test]
    fn slice_snapshots_keep_stop_side_relations_in_either_visit_order() {
        for stop_field in ["Conflicts", "PropagatesStopTo"] {
            let graph = |helpers| {
                BTreeMap::from([
                    ("app.service", unit(&[("Wants", helpers)])),
                    ("start.service", unit(&[("Requires", "app.slice")])),
                    ("stop.service", unit(&[(stop_field, "app.slice")])),
                    (
                        "app.slice",
                        unit(&[
                            ("ConsistsOf", "worker.service"),
                            ("BoundBy", "worker.service"),
                            ("RequiredBy", "worker.service"),
                        ]),
                    ),
                    ("worker.service", unit(&[])),
                ])
            };
            let stop_first =
                check_action(&graph("stop.service start.service"), "start", &[]).unwrap();
            let start_first =
                check_action(&graph("start.service stop.service"), "start", &[]).unwrap();
            let start_only = check_action(&graph("start.service"), "start", &[]).unwrap();
            let definition = &stop_first["app.slice"]["definition"];
            assert_eq!(definition, &start_first["app.slice"]["definition"]);
            for field in ["ConsistsOf", "BoundBy", "RequiredBy"] {
                assert_eq!(definition[field], "worker.service", "{stop_field}: {field}");
                assert!(start_only["app.slice"]["definition"].get(field).is_none());
            }
            assert!(!start_only.contains_key("worker.service"));
        }
    }

    #[test]
    fn active_slice_siblings_do_not_change_the_snapshot() {
        let graph = |members: &'static str| {
            BTreeMap::from([
                ("app.service", unit(&[("Requires", "app.slice")])),
                (
                    "app.slice",
                    unit(&[("ConsistsOf", members), ("RequiredBy", members)]),
                ),
            ])
        };
        let before = check_action(&graph("app.service"), "start", &[]).unwrap();
        let after = check_action(&graph("app.service worker.service"), "start", &[]).unwrap();
        assert_eq!(before["app.slice"], after["app.slice"]);
        assert!(
            before["app.slice"]["definition"]
                .get("ConsistsOf")
                .is_none()
        );
    }
}
