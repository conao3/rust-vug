//! Change plans: the fixed description of one switch between generations.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use vug::declaration::{Backend, Kind, RestartPolicy, VugOwner, overlaps};
use vug::nix_cache::{StorePath, signed::Object};
use vug::starlark::{digest, identifier, sha256};

use super::checked::absolute;
use super::files::{self, Leaf, Snapshot};
use super::host::{self, Acquisition};
use super::lock::Lock;
use super::login::{self, Pending, Session};
use super::manifest::next_generation;
use super::ownership::home_manager_owns;
use super::units::{self, ManagedUnit, UnitPlan};
use super::{Checked, E, Failure, Host, Inputs, LinkRoot, Manifest, evaluate, manifest, read_json};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanKind {
    Apply,
    Rollback,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PlanState {
    Ready,
    Blocked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum PlanCode {
    AcquisitionBlocked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum FileAction {
    None,
    Create,
    Replace,
    Remove,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    schema_version: u32,
    pub kind: PlanKind,
    pub plan_id: String,
    state: PlanState,
    code: Option<PlanCode>,
    pub fixed: Fixed,
    estimates: Value,
    pub os_observation: Value,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fixed {
    profile: ProfileIdentity,
    inputs: Inputs,
    declaration_digest: String,
    lock_digest: String,
    host_policy_digest: String,
    pub from_generation: Option<u64>,
    pub to_generation: u64,
    pub forward: bool,
    pub allow_protected: BTreeSet<String>,
    outputs: Vec<Output>,
    pub files: Vec<FilePlan>,
    pub units: Vec<UnitPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stable_current: Option<Snapshot>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub acquisition: BTreeMap<String, Acquisition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<Session>,
    preconditions_scope: Scope,
    preconditions: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileIdentity {
    host: String,
    uid: u32,
    id: String,
    kind: Kind,
    backend: Backend,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Output {
    package: String,
    output: String,
    store_path: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    files: Vec<String>,
    units: Vec<String>,
    reserved_generation: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilePlan {
    #[serde(default, skip_serializing_if = "LinkRoot::is_home")]
    pub root: LinkRoot,
    pub path: String,
    owner: VugOwner,
    action: FileAction,
    pub before: Snapshot,
    pub after: Leaf,
}

impl FilePlan {
    fn new(root: LinkRoot, path: String, before: Snapshot, after: Leaf) -> Self {
        let action = match (&before.leaf, &after) {
            (before, after) if before == after => FileAction::None,
            (_, Leaf::Missing) => FileAction::Remove,
            (Leaf::Missing, _) => FileAction::Create,
            _ => FileAction::Replace,
        };
        Self {
            root,
            path,
            owner: VugOwner::Vug,
            action,
            before,
            after,
        }
    }
}

impl Plan {
    pub fn stable_target(&self) -> Leaf {
        Leaf::Symlink(Path::new("profiles").join(self.id()).join("current"))
    }

    pub fn id(&self) -> &str {
        &self.fixed.profile.id
    }
    pub fn ensure_ready(&self) -> Result<(), E> {
        let blocked = self
            .fixed
            .acquisition
            .iter()
            .filter_map(|(path, a)| match a {
                Acquisition::Blocked { reason } => Some((path, reason)),
                _ => None,
            })
            .collect::<BTreeMap<_, _>>();
        if !blocked.is_empty() {
            let mut failure = Failure::invalid("plan has blocked store paths");
            failure.detail = json!({"blocked": blocked});
            return Err(failure);
        }
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self, E> {
        let plan: Self = read_json(path)?;
        if plan.schema_version != 1
            || match plan.ensure_ready() {
                Ok(()) => plan.state != PlanState::Ready || plan.code.is_some(),
                Err(_) => {
                    plan.state != PlanState::Blocked
                        || plan.code != Some(PlanCode::AcquisitionBlocked)
                }
            }
            || plan.fixed.to_generation == 0
            || (plan.fixed.login.is_some()
                && (!plan.fixed.forward || !plan.fixed.allow_protected.is_empty()))
            || !matches!(
                (plan.kind, plan.fixed.forward),
                (PlanKind::Apply, true) | (PlanKind::Rollback, false)
            )
            || digest(&plan.fixed).map_err(Failure::invalid)? != plan.plan_id
        {
            return Err(Failure::invalid("invalid saved plan"));
        }
        Ok(plan)
    }
    pub fn check_host(&self, host: &Host) -> Result<(), E> {
        if self.fixed.profile.host != host.ctx.host || self.fixed.profile.uid != host.uid {
            return Err(Failure::invalid(
                "plan does not apply to the local host and UID",
            ));
        }
        host.profile(self.id())?;
        Ok(())
    }
    pub fn reload(&self, host: &Host, reserved: bool) -> Result<(Self, Checked, Manifest), E> {
        self.check_host(host)?;
        self.ensure_ready()?;
        let checked = Checked::load(
            host,
            &self.fixed.inputs.declaration,
            Some(&self.fixed.inputs.lock),
        )?;
        if let Some(session) = &self.fixed.login {
            login::revalidate(host, session)?;
        }
        let (current, manifest) = make_plan(
            host,
            &checked,
            Request {
                rollback: (!self.fixed.forward).then_some(self.fixed.to_generation),
                allow: self.fixed.allow_protected.clone(),
                reservation: reserved.then_some(self.fixed.to_generation),
                session: self.fixed.login.as_ref(),
                acquisition: Some(&self.fixed.acquisition),
            },
        )?;
        if current.plan_id != self.plan_id || current.fixed != self.fixed {
            return Err(Failure::preconditions(
                "saved plan no longer matches current inputs and state",
            ));
        }
        Ok((current, checked, manifest))
    }
}

pub fn plan(
    host: &Host,
    path: &Path,
    lock: Option<&Path>,
    rollback: Option<u64>,
    allow: Vec<String>,
) -> Result<Plan, E> {
    let checked = Checked::load(host, path, lock)?;
    let len = allow.len();
    let allow: BTreeSet<_> = allow.into_iter().collect();
    if len != allow.len() {
        return Err(Failure::invalid("duplicate protected-unit override"));
    }
    let request = Request {
        rollback,
        allow,
        ..Request::default()
    };
    Ok(make_plan(host, &checked, request)?.0)
}

pub fn switch_plan(
    host: &Host,
    path: &Path,
    lock: Option<&Path>,
    allow: &[String],
    cli_candidate: Option<StorePath>,
) -> Result<(Plan, Option<StorePath>, BTreeSet<String>), E> {
    let path = absolute(path)?;
    let (declaration, modules) = evaluate(&path, &host.ctx)?;
    let declared_candidate = declaration
        .os
        .as_ref()
        .map(|os| os.candidate.parse::<StorePath>())
        .transpose()
        .map_err(Failure::invalid)?;
    if let (Some(cli), Some(declared)) = (&cli_candidate, &declared_candidate)
        && cli != declared
    {
        return Err(Failure::invalid(format!(
            "--os-candidate {cli} conflicts with os.candidate {declared}"
        )));
    }
    let candidate = cli_candidate.or(declared_candidate);
    let checked = Checked::load_evaluated(host, path, lock, declaration, modules)?;
    let profile = &checked.declaration.profile.id;
    let current = host
        .current(profile)?
        .map(|n| manifest(host, profile, n))
        .transpose()?;
    let distinct = allow.iter().collect::<BTreeSet<_>>();
    if distinct.len() != allow.len() {
        return Err(Failure::invalid("duplicate protected-unit override"));
    }
    let home_allow = allow
        .iter()
        .filter(|name| {
            checked.declaration.units.contains_key(*name)
                || checked.declaration.timers.contains_key(*name)
                || current
                    .as_ref()
                    .is_some_and(|m| m.units.contains_key(*name))
        })
        .cloned()
        .collect();
    let request = Request {
        allow: home_allow,
        ..Request::default()
    };
    let (plan, _) = make_plan(host, &checked, request)?;
    let mut guarded: BTreeSet<_> = checked.trust.protected_units.into_iter().collect();
    guarded.insert("tmux-server.service".into());
    Ok((plan, candidate, guarded))
}

pub fn login_plan(host: &Host, pending: &Pending, session: &Session) -> Result<Plan, E> {
    let checked = Checked::load(
        host,
        &pending.inputs.declaration,
        Some(&pending.inputs.lock),
    )?;
    Ok(make_plan(
        host,
        &checked,
        Request {
            session: Some(session),
            ..Request::default()
        },
    )?
    .0)
}

/// How a plan is derived beyond the checked inputs.
#[derive(Default)]
struct Request<'a> {
    /// The retained generation to return to.
    rollback: Option<u64>,
    /// Protected units that may change.
    allow: BTreeSet<String>,
    /// The generation number an operation already reserved.
    reservation: Option<u64>,
    /// The login that promotes deferred units.
    session: Option<&'a Session>,
    /// The acquisition a saved plan fixed.
    acquisition: Option<&'a BTreeMap<String, Acquisition>>,
}

/// The generation a plan leads to, before its units are classified.
struct Target {
    number: u64,
    generating: bool,
    manifest: Manifest,
    units: BTreeMap<String, ManagedUnit>,
    objects: Vec<Object>,
}

fn make_plan(host: &Host, checked: &Checked, request: Request<'_>) -> Result<(Plan, Manifest), E> {
    let id = &checked.declaration.profile.id;
    let from = host.current(id)?;
    let old = from.map(|n| manifest(host, id, n)).transpose()?;
    let mut target = target(host, checked, &request)?;
    if from == Some(target.number) {
        return Err(Failure::invalid("target is already active"));
    }
    let input_digest = digest(&(&checked.hashes, &checked.trust)).map_err(Failure::invalid)?;
    let promote = select_units(
        host,
        checked,
        old.as_ref(),
        &mut target,
        request.session,
        &input_digest,
    )?;
    let stable_current = match checked.declaration.profile.kind {
        Kind::Home => Some(stable_current(host)?),
        _ => None,
    };
    let mut files = plan_files(host, checked, old.as_ref(), &target)?;
    let dotfiles_changed = old
        .as_ref()
        .is_some_and(|old| dotfiles_changed(old, &target.manifest));
    let (unit_plans, active, seen) = units::plan(
        host,
        &checked.trust,
        old.as_ref(),
        std::mem::take(&mut target.units),
        &request.allow,
        &promote,
        (!target.generating, dotfiles_changed),
    )?;
    target.manifest.units = active;
    if target.generating && request.session.is_none() {
        defer_units(&mut target.manifest, &unit_plans, checked, &input_digest);
    }
    files.extend(plan_wants(host, id, old.as_ref(), &target.manifest)?);

    let to = target.number;
    let preconditions = digest(&json!({
        "from_generation": from, "reserved_generation": to, "input_hashes": checked.hashes,
        "files": files, "units": seen,
    }))
    .map_err(Failure::invalid)?;
    let preconditions_scope = Scope {
        files: files.iter().map(|f| f.path.clone()).collect(),
        units: seen.keys().cloned().collect(),
        reserved_generation: to,
    };
    let acquisition = acquisition(host, checked, &target, request.acquisition)?;
    let profile = &checked.declaration.profile;
    let fixed = Fixed {
        profile: ProfileIdentity {
            host: host.ctx.host.clone(),
            uid: host.uid,
            id: id.clone(),
            kind: profile.kind,
            backend: profile.store_backend,
        },
        inputs: checked.inputs.clone(),
        declaration_digest: target
            .manifest
            .declaration
            .digest()
            .map_err(Failure::invalid)?,
        lock_digest: target.manifest.lock.lock_digest.clone(),
        host_policy_digest: digest(&checked.trust).map_err(Failure::invalid)?,
        from_generation: from,
        to_generation: to,
        forward: target.generating,
        allow_protected: request.allow,
        outputs: outputs(&target.manifest.lock),
        files,
        units: unit_plans,
        stable_current,
        acquisition,
        login: request.session.cloned(),
        preconditions_scope,
        preconditions,
    };
    Ok((
        Plan::new(fixed, checked, &target.manifest)?,
        target.manifest,
    ))
}

impl Plan {
    fn new(fixed: Fixed, checked: &Checked, target: &Manifest) -> Result<Self, E> {
        let count = |wanted: fn(&Acquisition) -> bool| {
            fixed.acquisition.values().filter(|a| wanted(a)).count()
        };
        let blocked = count(|a| matches!(a, Acquisition::Blocked { .. })) > 0;
        let missing = count(|a| !matches!(a, Acquisition::LocalPresent));
        let estimates = json!({
            "observed_at": host::utc(),
            "substituters": checked.trust.substituters.keys().collect::<Vec<_>>(),
            "compressed_bytes": null,
            "missing_paths": missing,
            "units": fixed.units.iter()
                .map(|u| json!({"name": u.name, "active_state": u.active_state}))
                .collect::<Vec<_>>(),
        });
        Ok(Self {
            schema_version: 1,
            kind: if fixed.forward {
                PlanKind::Apply
            } else {
                PlanKind::Rollback
            },
            state: if blocked {
                PlanState::Blocked
            } else {
                PlanState::Ready
            },
            code: blocked.then_some(PlanCode::AcquisitionBlocked),
            plan_id: digest(&fixed).map_err(Failure::invalid)?,
            fixed,
            estimates,
            os_observation: Value::Null,
            warnings: target.declaration.warnings.clone(),
        })
    }
}

/// The new generation built from the inputs, or the retained one to return to.
fn target(host: &Host, checked: &Checked, request: &Request<'_>) -> Result<Target, E> {
    let profile = &checked.declaration.profile;
    let id = &profile.id;
    let Some(number) = request.rollback else {
        let number = match request.reservation {
            Some(n) => n,
            None => next_generation(host, id)?,
        };
        let dir = host.generation(id, number)?;
        let secrets = &checked.declaration.secrets;
        return Ok(Target {
            number,
            generating: true,
            manifest: Manifest {
                declaration: checked.declaration.clone(),
                lock: checked.lock.clone(),
                files: checked
                    .file_data
                    .keys()
                    .map(|k| (k.clone(), dir.join("files").join(k)))
                    .collect(),
                file_hashes: checked
                    .file_data
                    .iter()
                    .map(|(k, f)| (k.clone(), sha256(f)))
                    .collect(),
                secret_hashes: secrets
                    .iter()
                    .map(|(id, secret)| (id.clone(), sha256(&checked.data[&secret.sops_file])))
                    .collect(),
                units: BTreeMap::new(),
                deferred_units: BTreeMap::new(),
                pending_login: None,
                edited: BTreeMap::new(),
            },
            units: units::build(host, checked, number)?,
            objects: checked.objects.clone(),
        });
    };
    let manifest = manifest(host, id, number)?;
    manifest
        .declaration
        .check_target(&host.ctx)
        .map_err(Failure::invalid)?;
    if manifest.declaration.profile != *profile {
        return Err(Failure::invalid(
            "rollback generation uses a different profile",
        ));
    }
    let objects = manifest
        .lock
        .clone()
        .validate(&manifest.declaration, &checked.trust)
        .map_err(Failure::invalid)?;
    Ok(Target {
        number,
        generating: false,
        units: manifest.units.clone(),
        manifest,
        objects,
    })
}

/// Narrows a login plan to the units its session promotes, which it returns,
/// and adds the login watcher where a unit waits for the next login.
fn select_units(
    host: &Host,
    checked: &Checked,
    old: Option<&Manifest>,
    target: &mut Target,
    session: Option<&Session>,
    input_digest: &str,
) -> Result<BTreeSet<String>, E> {
    if let Some(session) = session {
        let old = old.ok_or_else(|| Failure::preconditions("no active generation"))?;
        let pending = old
            .pending_login
            .as_ref()
            .filter(|p| {
                p.inputs == checked.inputs && p.input_digest == input_digest && p.accepts(session)
            })
            .ok_or_else(|| Failure::preconditions("deferred inputs or login changed"))?;
        let promote = pending.names.clone();
        let mut desired = std::mem::replace(&mut target.units, old.units.clone());
        for name in &promote {
            match desired.remove(name) {
                Some(unit) => target.units.insert(name.clone(), unit),
                None => target.units.remove(name),
            };
        }
        target.manifest.deferred_units = old
            .deferred_units
            .iter()
            .filter(|(name, _)| !promote.contains(*name))
            .map(|(name, policy)| (name.clone(), *policy))
            .collect();
        return Ok(promote);
    }
    let watcher = login::watcher_name(&checked.declaration.profile.id);
    let old_units = || old.into_iter().flat_map(|m| &m.units);
    if target.generating
        && (old_units().any(|(name, _)| *name == watcher)
            || target
                .units
                .iter()
                .chain(old_units())
                .any(|(_, unit)| unit.policy == RestartPolicy::NextLogin))
    {
        let unit = login::watcher(host, checked, target.number)?;
        target.units.insert(watcher, unit);
    }
    Ok(BTreeSet::new())
}

/// Records the units left for a later apply and the login that promotes them.
fn defer_units(target: &mut Manifest, plans: &[UnitPlan], checked: &Checked, input_digest: &str) {
    target.deferred_units = plans
        .iter()
        .filter_map(|u| u.deferred_policy.map(|p| (u.name.clone(), p)))
        .collect();
    let names = plans
        .iter()
        .filter(|u| !u.protected && u.deferred_policy == Some(RestartPolicy::NextLogin))
        .map(|u| u.name.clone())
        .collect::<BTreeSet<_>>();
    if !names.is_empty() {
        target.pending_login = Some(Pending {
            names,
            inputs: checked.inputs.clone(),
            input_digest: input_digest.to_owned(),
            enqueued: None,
        });
    }
}

/// The state directory's `current` link, which must be absent or vug's own.
fn stable_current(host: &Host) -> Result<Snapshot, E> {
    let before = if files::private_dir(&host.state, host.uid, false)? {
        files::snapshot(&host.state, "current")?
    } else {
        Snapshot {
            parents: vec![],
            missing_parents: 0,
            leaf: Leaf::Missing,
            backup: false,
        }
    };
    let owned = match &before.leaf {
        Leaf::Missing => true,
        Leaf::Symlink(link) => {
            let profile = link
                .parent()
                .and_then(Path::file_name)
                .and_then(|id| id.to_str());
            profile.is_some_and(|id| {
                identifier(id) && *link == Path::new("profiles").join(id).join("current")
            })
        }
        _ => false,
    };
    if before.backup || !owned {
        return Err(Failure::collision("current", "unmanaged"));
    }
    Ok(Snapshot {
        parents: vec![],
        missing_parents: 0,
        ..before
    })
}

fn plan_files(
    host: &Host,
    checked: &Checked,
    old: Option<&Manifest>,
    target: &Target,
) -> Result<Vec<FilePlan>, E> {
    let next_files = &target.manifest.files;
    old.into_iter()
        .flat_map(|m| m.files.keys())
        .chain(next_files.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|path| {
            check_reserved(host, checked, path)?;
            let prior = old.and_then(|m| m.files.get(path)).map(PathBuf::as_path);
            let next = next_files.get(path);
            let before = files::snapshot(&host.home, path)?;
            if before.backup {
                return Err(Failure::collision(&format!("{path}.backup"), "unmanaged"));
            }
            if let Some(file) = next.filter(|_| target.manifest.edited.contains_key(path)) {
                return Err(Failure::edited(path, file));
            }
            let owner = before.leaf.owner(prior);
            let edit = old.and_then(|m| m.edited.get(path));
            if let (Some(content), Some(file)) = (edit, prior) {
                // The edit is still visible at `path`: only a declaration with
                // the same content may replace it.
                let kept = content.is_some()
                    && next.is_some()
                    && content.as_ref() == target.manifest.file_hashes.get(path);
                if owner == "vug" && !kept {
                    return Err(Failure::edited(path, file));
                }
            }
            let released = edit.is_some() && before.leaf == Leaf::Missing;
            if (prior.is_some() && owner != "vug" && !released)
                || !matches!(owner, "unowned" | "vug")
            {
                return Err(Failure::collision(path, owner));
            }
            let after = next.map_or(Leaf::Missing, |p| Leaf::Symlink(p.clone()));
            Ok(FilePlan::new(LinkRoot::Home, path.clone(), before, after))
        })
        .collect()
}

/// Refuses paths the trust policy, vug itself or Home Manager holds.
fn check_reserved(host: &Host, checked: &Checked, path: &str) -> Result<(), E> {
    let own = [
        host.state.clone(),
        host.store.clone(),
        host.trust.clone(),
        host.unit_dir(),
    ];
    if checked
        .trust
        .reserved_paths
        .iter()
        .any(|p| overlaps(p, path))
        || own
            .iter()
            .filter_map(|p| p.strip_prefix(&host.home).ok()?.to_str())
            .any(|p| overlaps(p, path))
        || home_manager_owns(host, path)?
    {
        return Err(Failure::collision(path, "home-manager/reserved"));
    }
    Ok(())
}

fn dotfiles_changed(old: &Manifest, target: &Manifest) -> bool {
    old.declaration
        .dotfiles
        .keys()
        .chain(target.declaration.dotfiles.keys())
        .any(|path| old.file_hashes.get(path) != target.file_hashes.get(path))
}

/// The `*.wants` links of the login watcher and of enabled timers.
fn plan_wants(
    host: &Host,
    profile: &str,
    old: Option<&Manifest>,
    target: &Manifest,
) -> Result<Vec<FilePlan>, E> {
    let empty = BTreeMap::new();
    let old_units = old.map_or(&empty, |m| &m.units);
    let watcher = login::watcher_name(profile);
    let mut plans = vec![];
    for name in old_units
        .keys()
        .chain(target.units.keys())
        .collect::<BTreeSet<_>>()
    {
        let group = if *name == watcher {
            "default.target.wants"
        } else if vug::declaration::timer_name(name) {
            "timers.target.wants"
        } else {
            continue;
        };
        let path = host.unit_path(&format!("{group}/{name}"));
        let leaf = |managed: &BTreeMap<String, ManagedUnit>| {
            if managed
                .get(name)
                .is_some_and(|u| u.timer.as_ref().is_none_or(|t| t.enabled))
            {
                Leaf::Symlink(PathBuf::from("..").join(name))
            } else {
                Leaf::Missing
            }
        };
        let before = files::snapshot(host.unit_root(), &path)?;
        if before.backup || before.leaf != leaf(old_units) {
            return Err(Failure::collision(&path, before.leaf.owner(None)));
        }
        let after = leaf(&target.units);
        plans.push(FilePlan::new(host.units.root, path, before, after));
    }
    Ok(plans)
}

fn outputs(lock: &Lock) -> Vec<Output> {
    lock.attributes
        .iter()
        .flat_map(|(package, attr)| {
            attr.outputs.iter().map(move |(output, path)| Output {
                package: package.clone(),
                output: output.clone(),
                store_path: path.store_path.clone(),
            })
        })
        .collect()
}

/// Classifies the target's closure, or accepts the classification a saved plan
/// fixed when it still describes that closure.
fn acquisition(
    host: &Host,
    checked: &Checked,
    target: &Target,
    saved: Option<&BTreeMap<String, Acquisition>>,
) -> Result<BTreeMap<String, Acquisition>, E> {
    let profile = &checked.declaration.profile;
    let lock = &target.manifest.lock;
    let Some(saved) = saved else {
        return host::plan_acquisition(host, profile, lock, &checked.trust, &target.objects);
    };
    let derivations = lock.derivations();
    if !saved.keys().eq(lock.closure.keys())
        || saved.iter().any(|(path, value)| match value {
            Acquisition::LocalBuild { drv_path } => {
                profile.store_backend != Backend::NixDaemon
                    || derivations.get(path.as_str()).copied() != Some(drv_path.as_str())
            }
            Acquisition::Blocked { .. } => true,
            _ => false,
        })
    {
        return Err(Failure::preconditions(
            "saved acquisition does not match the locked closure",
        ));
    }
    Ok(saved.clone())
}
