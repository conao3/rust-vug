use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use vug::declaration::Backend;
use vug::starlark::lowercase_hex;

use crate::environment::files::{self, Leaf};
use crate::environment::host::{self, UnitState};
use crate::environment::login::{self, Session, Stamp};
use crate::environment::plan::PlanKind;
use crate::environment::units::{self, UnitAction};
use crate::environment::{self as env, Checked, E, Failure, Host, LinkRoot, Manifest, Plan};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Accepted,
    Running,
    Succeeded,
    Aborted,
    RolledBack,
    NeedsRecovery,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Accepted,
    Preflight,
    Fetching,
    Prepared,
    Rechecking,
    Switching,
    UnitActions,
    Recovering,
    Finished,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum EventKind {
    Intent,
    Done,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Pending,
    Deferred,
    Done,
    Failed,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Recovery {
    None,
    Recover,
    Replan,
}

#[derive(Deserialize, Serialize)]
struct Status {
    schema_version: u32,
    operation_id: String,
    plan_id: String,
    profile: String,
    state: State,
    phase: Phase,
    code: Option<String>,
    result_exit_code: Option<i32>,
    from_generation: Option<u64>,
    to_generation: u64,
    active_generation: Option<u64>,
    journal: PathBuf,
    units: Vec<UnitResult>,
    #[serde(default)]
    avoided_local_builds: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    os: Option<Value>,
    recovery: Value,
    detail: Value,
    boot_id: String,
    #[serde(default)]
    recovery_attempt: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    login_invocation: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    sequence: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

#[derive(Deserialize, Serialize)]
struct UnitResult {
    name: String,
    action: UnitAction,
    result: Outcome,
}

impl Status {
    fn terminal(&self) -> bool {
        !matches!(self.state, State::Accepted | State::Running)
    }
    /// Finished without anything left to recover.
    fn settled(&self) -> bool {
        self.terminal() && self.state != State::NeedsRecovery
    }
    fn interrupted(&mut self) {
        self.finish(
            State::NeedsRecovery,
            Some(&Failure::io("worker interrupted")),
        );
    }
    fn finish(&mut self, state: State, error: Option<&E>) {
        self.state = state;
        self.phase = Phase::Finished;
        self.code = error.map(|e| e.code.to_owned());
        self.result_exit_code = Some(error.map_or(0, |e| e.exit));
        self.detail = error.map_or(Value::Null, |e| e.detail.clone());
        let action = match state {
            State::NeedsRecovery => Recovery::Recover,
            State::Aborted | State::RolledBack => Recovery::Replan,
            _ => Recovery::None,
        };
        self.recovery = json!({"action": action, "operation_id": self.operation_id});
    }
}

#[derive(Deserialize, Serialize)]
struct Event {
    seq: u64,
    at: String,
    phase: Phase,
    event: EventKind,
    target: String,
    code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unit: Option<JobState>,
}

#[derive(Deserialize, Serialize)]
struct JobState {
    boot: String,
    active: String,
    invocation: String,
}

impl JobState {
    fn matches(&self, state: &UnitState, boot: &str) -> bool {
        self.boot == boot && same_activity(state, &self.active, &self.invocation)
    }
}

fn same_activity(state: &UnitState, active: &str, invocation: &str) -> bool {
    matches!(state.get("Job"), "" | "0")
        && state.get("ActiveState") == active
        && state.get("InvocationID") == invocation
}

struct Operation {
    dir: PathBuf,
    plan: Plan,
    status: Status,
    seq: u64,
}

fn operation_id(id: &str) -> bool {
    id.len() == 36
        && id
            .split('-')
            .zip([8, 4, 4, 4, 12])
            .all(|(s, n)| lowercase_hex(s, n))
        && id.split('-').count() == 5
}

fn new_id() -> Result<String, E> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(Failure::io)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

pub fn boot_id() -> Result<String, E> {
    Ok(fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map_err(Failure::io)?
        .trim()
        .to_owned())
}

fn next_sequence(host: &Host) -> Result<u64, E> {
    let dir = host.state.join("operations");
    files::private_dir(&dir, host.uid, true)?;
    let path = dir.join("last-sequence");
    let current = match fs::read_to_string(&path) {
        Ok(text) => text.trim().parse::<u64>().map_err(Failure::io)?,
        Err(e) if e.kind() == ErrorKind::NotFound => 0,
        Err(e) => return Err(Failure::io(e)),
    };
    let next = current
        .checked_add(1)
        .ok_or_else(|| Failure::io("operation sequence counter exhausted"))?;
    env::save(&path, next.to_string().as_bytes())?;
    Ok(next)
}

fn opdir(host: &Host, id: &str) -> Result<PathBuf, E> {
    if !operation_id(id) {
        return Err(Failure::invalid("invalid operation UUID"));
    }
    let dir = host.state.join("operations").join(id);
    if !files::private_dir(&dir, host.uid, false)? {
        return Err(Failure::invalid("operation not found"));
    }
    Ok(dir)
}

impl Operation {
    fn load(host: &Host, id: &str, recover: bool) -> Result<Self, E> {
        let dir = opdir(host, id)?;
        let plan = Plan::load(&dir.join("plan.json"))?;
        let journal = PathBuf::from(format!("operations/{id}/events.jsonl"));
        let (status, seq) = if recover {
            let status = env::read_json(&dir.join("status.json"))?;
            (status, read_events(&dir)?.last().map_or(0, |e| e.seq))
        } else {
            (
                Status {
                    schema_version: 1,
                    operation_id: id.into(),
                    plan_id: plan.plan_id.clone(),
                    profile: plan.id().to_owned(),
                    state: State::Accepted,
                    phase: Phase::Accepted,
                    code: None,
                    result_exit_code: None,
                    from_generation: plan.fixed.from_generation,
                    to_generation: plan.fixed.to_generation,
                    active_generation: host.current(plan.id())?,
                    journal,
                    units: plan
                        .fixed
                        .units
                        .iter()
                        .map(|u| UnitResult {
                            name: u.name.clone(),
                            action: u.action,
                            result: match u.action {
                                UnitAction::Deferred => Outcome::Deferred,
                                UnitAction::None => Outcome::Done,
                                _ => Outcome::Pending,
                            },
                        })
                        .collect(),
                    avoided_local_builds: vec![],
                    os: if dir.join("os.json").exists() {
                        Some(env::read_json(&dir.join("os.json"))?)
                    } else {
                        None
                    },
                    recovery: Value::Null,
                    detail: Value::Null,
                    boot_id: boot_id()?,
                    recovery_attempt: 0,
                    login_invocation: plan
                        .fixed
                        .login
                        .as_ref()
                        .and_then(|_| std::env::var("INVOCATION_ID").ok()),
                    sequence: next_sequence(host)?,
                },
                0,
            )
        };
        Ok(Self {
            dir,
            plan,
            status,
            seq,
        })
    }
    fn snapshot(&self) -> Result<(), E> {
        env::save_json(&self.dir.join("status.json"), &self.status)
    }
    fn phase(&mut self, state: State, phase: Phase) -> Result<(), E> {
        self.status.state = state;
        self.status.phase = phase;
        self.snapshot()
    }
    fn event(&mut self, event: EventKind, target: &str, code: Option<&str>) -> Result<(), E> {
        self.write_event(event, target, code, None)
    }
    fn write_event(
        &mut self,
        event: EventKind,
        target: &str,
        code: Option<&str>,
        unit: Option<JobState>,
    ) -> Result<(), E> {
        self.seq += 1;
        let line = Event {
            seq: self.seq,
            at: host::utc(),
            phase: self.status.phase,
            event,
            target: target.into(),
            code: code.map(str::to_owned),
            unit,
        };
        let mut file = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.dir.join("events.jsonl"))
            .map_err(Failure::io)?;
        let mut line = serde_json::to_vec(&line).map_err(Failure::io)?;
        line.push(b'\n');
        file.write_all(&line).map_err(Failure::io)?;
        file.sync_all().map_err(Failure::io)?;
        File::open(&self.dir)
            .and_then(|d| d.sync_all())
            .map_err(Failure::io)
    }
    fn action(&mut self, target: &str, f: impl FnOnce() -> Result<(), E>) -> Result<(), E> {
        self.event(EventKind::Intent, target, None)?;
        match f() {
            Ok(()) => self.event(EventKind::Done, target, None),
            Err(error) => {
                self.event(EventKind::Error, target, Some(error.code))?;
                Err(error)
            }
        }
    }
    fn job(
        &mut self,
        host: &Host,
        plan: &units::UnitPlan,
        protected: &BTreeSet<String>,
    ) -> Result<(), E> {
        let target = format!("job:{}", plan.name);
        self.event(EventKind::Intent, &target, None)?;
        if let Err(error) = units::run_job(host, plan, protected) {
            self.event(EventKind::Error, &target, Some(error.code))?;
            return Err(error);
        }
        let state = UnitState::fetch(&plan.name)?;
        let active = state.active()?;
        if !matches!(state.get("Job"), "" | "0")
            || (active && (plan.action == UnitAction::Stop || state.get("InvocationID").is_empty()))
        {
            return Err(Failure::io("unit job outcome could not be confirmed"));
        }
        let observed = JobState {
            boot: boot_id()?,
            active: state.get("ActiveState").into(),
            invocation: state.get("InvocationID").into(),
        };
        self.write_event(EventKind::Done, &target, None, Some(observed))
    }
}

fn read_events(dir: &Path) -> Result<Vec<Event>, E> {
    let path = dir.join("events.jsonl");
    if !path.exists() {
        return Ok(vec![]);
    }
    let data = crate::environment::lock::read_file(&path, 32 * 1024 * 1024).map_err(Failure::io)?;
    parse_events(&data)
}

fn parse_events(data: &str) -> Result<Vec<Event>, E> {
    if data.is_empty() {
        return Ok(vec![]);
    }
    if let Some(body) = data.strip_suffix('\n') {
        if body.is_empty() {
            return Ok(vec![]);
        }
        let lines: Vec<&str> = body.split('\n').collect();
        let mut events = Vec::with_capacity(lines.len());
        for &line in &lines[..lines.len() - 1] {
            events.push(serde_json::from_str(line).map_err(Failure::io)?);
        }
        if let Ok(last) = serde_json::from_str(lines[lines.len() - 1]) {
            events.push(last);
        }
        return Ok(events);
    }
    let Some((complete, _incomplete_tail)) = data.rsplit_once('\n') else {
        return Ok(vec![]);
    };
    if complete.is_empty() {
        return Ok(vec![]);
    }
    complete
        .split('\n')
        .map(|line| serde_json::from_str(line).map_err(Failure::io))
        .collect()
}

fn read_status(host: &Host, dir: &Path) -> Result<Status, E> {
    let mut status: Status = env::read_json(&dir.join("status.json"))?;
    if !status.terminal() {
        let unit = if status.login_invocation.is_some() {
            login::watcher_name(&status.profile)
        } else {
            format!("vug-apply-{}.service", status.operation_id)
        };
        let unit = UnitState::fetch(&unit)?;
        if status.boot_id != boot_id()?
            || !matches!(
                unit.get("ActiveState"),
                "active" | "activating" | "reloading"
            )
            || status
                .login_invocation
                .as_ref()
                .is_some_and(|id| id != unit.get("InvocationID"))
        {
            status = env::read_json(&dir.join("status.json"))?;
            if !status.terminal() {
                status.interrupted();
                status.active_generation = host.current(&status.profile)?;
            }
        }
    }
    Ok(status)
}

fn workers(host: &Host) -> Result<Vec<(PathBuf, Status)>, E> {
    let entries = match fs::read_dir(host.state.join("operations")) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(Failure::io(e)),
    };
    let mut result = vec![];
    for item in entries {
        let item = item.map_err(Failure::io)?;
        let path = item.path();
        if !item.file_type().map_err(Failure::io)?.is_dir() || !path.join("status.json").exists() {
            continue;
        }
        match read_status(host, &path) {
            Ok(status) => result.push((path, status)),
            Err(error) => {
                eprintln!(
                    "ignoring unreadable operation {}: {}",
                    path.display(),
                    error.message
                );
            }
        }
    }
    result.sort_by(|(_, left), (_, right)| {
        (left.sequence, left.operation_id.as_str())
            .cmp(&(right.sequence, right.operation_id.as_str()))
    });
    Ok(result)
}

pub fn status(host: &Host, operation: Option<&str>, profile: Option<&str>) -> Result<Value, E> {
    if let Some(operation) = operation {
        return serde_json::to_value(read_status(host, &opdir(host, operation)?)?)
            .map_err(Failure::io);
    }
    let id = profile.ok_or_else(|| Failure::invalid("profile or operation is required"))?;
    let current = host.current(id)?;
    let (deferred, edited) = match current {
        Some(n) => {
            let manifest = env::manifest(host, id, n)?;
            (
                manifest.deferred_units,
                manifest.edited.into_keys().collect(),
            )
        }
        None => Default::default(),
    };
    let edited: Vec<String> = edited;
    let operations: Vec<_> = workers(host)?
        .into_iter()
        .map(|(_, s)| s)
        .filter(|s| s.profile == id)
        .collect();
    let pending: Vec<_> = operations.iter().filter(|s| !s.settled()).collect();
    Ok(
        json!({"schema_version":1, "profile":id, "active_generation":current, "latest":operations.last(), "pending":pending, "deferred_units":deferred, "edited_files":edited}),
    )
}

fn from_dir(host: &Host, id: &str, recover: bool, wait: bool) -> Result<(Value, i32), E> {
    host::require_linger(&host.ctx.user)?;
    let executable = fixed_worker(host)?;
    let dir = opdir(host, id)?;
    let previous_attempt = if recover {
        let status = read_status(host, &dir)?;
        if status.state != State::NeedsRecovery {
            return Err(Failure::invalid("operation does not require recovery"));
        }
        Some(status.recovery_attempt)
    } else {
        None
    };
    let settings = [
        "HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "PATH",
    ];
    let pairs: Vec<_> = settings
        .into_iter()
        .filter_map(|k| std::env::var_os(k).map(|p| (k, PathBuf::from(p))))
        .collect();
    let vars = pairs
        .iter()
        .map(|(k, p)| (*k, p.as_path()))
        .collect::<Vec<_>>();
    let args = [
        "__home-worker",
        if recover { "recover" } else { "apply" },
        id,
    ];
    host::systemd_launch(id, &executable, &args, &vars)?;
    let started = Instant::now();
    loop {
        let step: Option<Status> = if dir.join("status.json").exists() {
            Some(read_status(host, &dir)?)
        } else {
            None
        };
        if let Some(step) = step.filter(|s| previous_attempt.is_none_or(|n| n < s.recovery_attempt))
        {
            if !wait || step.terminal() {
                let code = if wait {
                    step.result_exit_code.unwrap_or_default()
                } else {
                    0
                };
                return Ok((serde_json::to_value(step).map_err(Failure::io)?, code));
            }
        } else if started.elapsed() > Duration::from_secs(20) {
            let unit = format!("vug-apply-{id}.service");
            if !matches!(
                UnitState::fetch(&unit)?.get("ActiveState"),
                "active" | "activating"
            ) {
                return Err(Failure::io("worker stopped before accepting the operation"));
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn fixed_worker(host: &Host) -> Result<PathBuf, E> {
    let path = std::env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(Failure::io)?;
    let in_store = path
        .strip_prefix("/nix/store")
        .ok()
        .and_then(|p| p.components().next())
        .map(|p| Path::new("/nix/store").join(p))
        .is_some_and(|object| {
            object
                .to_str()
                .is_some_and(|p| crate::environment::lock::store_path(p).is_ok())
        });
    let metadata = fs::metadata(&path).map_err(Failure::io)?;
    if !metadata.is_file() || metadata.mode() & 0o022 != 0 {
        return Err(Failure::invalid("worker executable is not immutable"));
    }
    if !in_store {
        // A standalone release: no other user may replace it or a directory above it.
        let owned = |m: &fs::Metadata| m.uid() == 0 || m.uid() == host.uid;
        if !owned(&metadata) {
            return Err(Failure::invalid("worker executable has a foreign owner"));
        }
        for dir in path.ancestors().skip(1) {
            let m = fs::metadata(dir).map_err(Failure::io)?;
            if !owned(&m) || (m.mode() & 0o022 != 0 && m.mode() & 0o1000 == 0) {
                return Err(Failure::invalid(format!(
                    "worker executable directory {} is writable by others",
                    dir.display()
                )));
            }
        }
    }
    Ok(path)
}

pub fn apply(host: &Host, path: &Path, wait: bool) -> Result<(Value, i32), E> {
    apply_plan(host, &Plan::load(path)?, wait, None)
}

pub fn apply_plan(
    host: &Host,
    plan: &Plan,
    wait: bool,
    os: Option<&Value>,
) -> Result<(Value, i32), E> {
    plan.ensure_ready()?;
    if plan.fixed.login.is_some() {
        return Err(Failure::invalid(
            "login plans can only be executed by the login watcher",
        ));
    }
    plan.check_host(host)?;
    if os.is_none() {
        host::require_linger(&host.ctx.user)?;
        fixed_worker(host)?;
    }
    host.initialize()?;
    let id = save_plan(host, plan)?;
    if let Some(os) = os {
        env::save_json(&opdir(host, &id)?.join("os.json"), os)?;
    }
    match from_dir(host, &id, false, wait) {
        Ok(result) => Ok(result),
        Err(error) if os.is_some() => {
            let _guard = host.exclusive()?;
            let mut op = Operation::load(host, &id, false)?;
            if !op.dir.join("status.json").exists() {
                op.status.finish(State::Aborted, Some(&error));
                op.snapshot()?;
                Ok((
                    serde_json::to_value(op.status).map_err(Failure::io)?,
                    error.exit,
                ))
            } else {
                Err(error)
            }
        }
        Err(error) => Err(error),
    }
}

fn save_plan(host: &Host, plan: &Plan) -> Result<String, E> {
    let id = new_id()?;
    let dir = host.state.join("operations").join(&id);
    files::private_dir(&dir, host.uid, true)?;
    env::save_json(&dir.join("plan.json"), plan)?;
    Ok(id)
}

/// Applies the units deferred to `session` and returns the exit code of that
/// operation, or 0 when nothing waits for this login. An error means the login
/// was not claimed; once claimed, a failure is reported only by the exit code.
pub fn login(host: &Host, profile: &str, session: &Session) -> Result<i32, E> {
    let _guard = host.exclusive()?;
    let Some(n) = host.current(profile)? else {
        return Ok(0);
    };
    let Some(pending) = env::manifest(host, profile, n)?.pending_login else {
        return Ok(0);
    };
    if !pending.accepts(session) || !login::claim(host, profile, session)? {
        return Ok(0);
    }
    let apply = || {
        let plan = env::login_plan(host, &pending, session)?;
        if plan.id() != profile {
            return Err(Failure::preconditions("deferred profile changed"));
        }
        let id = save_plan(host, &plan)?;
        run(host, &mut Operation::load(host, &id, false)?)
    };
    Ok(apply().unwrap_or_else(|error: E| {
        eprintln!("deferred login application: {}", error.message);
        error.exit
    }))
}

pub fn recover(host: &Host, id: &str, wait: bool) -> Result<(Value, i32), E> {
    from_dir(host, id, true, wait)
}

pub fn worker(host: &Host, id: &str, recover: bool) -> Result<i32, E> {
    let _guard = host.exclusive()?;
    let mut op = Operation::load(host, id, recover)?;
    if recover {
        if op.status.settled() {
            return Err(Failure::invalid("operation does not require recovery"));
        }
        op.status.recovery_attempt = op
            .status
            .recovery_attempt
            .checked_add(1)
            .ok_or_else(|| Failure::invalid("recovery attempt counter exhausted"))?;
        op.status.boot_id = boot_id()?;
        op.status.login_invocation = None;
        op.phase(State::Running, Phase::Recovering)?;
        let error = Failure::io("recovering an interrupted operation");
        return finish(host, &mut op, Err(error), true);
    }
    run(host, &mut op)
}

fn run(host: &Host, op: &mut Operation) -> Result<i32, E> {
    op.snapshot()?;
    let result = perform(host, op);
    let switched = matches!(op.status.phase, Phase::Switching | Phase::UnitActions);
    finish(host, op, result, switched)
}

fn finish(
    host: &Host,
    op: &mut Operation,
    result: Result<(), E>,
    switched: bool,
) -> Result<i32, E> {
    match result {
        Ok(()) => op.status.finish(State::Succeeded, None),
        Err(error) => {
            eprintln!("{}", error.message);
            if switched {
                op.phase(State::Running, Phase::Recovering)?;
                let failed = if error.exit == crate::version::other_status() {
                    error
                } else {
                    Failure::io(&error.message)
                };
                match restore(host, op) {
                    Ok(()) => op.status.finish(State::RolledBack, Some(&failed)),
                    Err(recovery) => {
                        eprintln!("{}", recovery.message);
                        op.status.finish(State::NeedsRecovery, Some(&recovery));
                    }
                }
            } else {
                cleanup_unswitched_generation(host, op);
                op.status.finish(State::Aborted, Some(&error));
            }
        }
    }
    op.status.active_generation = host.current(op.plan.id())?;
    op.snapshot()?;
    Ok(op.status.result_exit_code.unwrap())
}

fn cleanup_unswitched_generation(host: &Host, op: &Operation) {
    if !op.plan.fixed.forward {
        return;
    }
    let reserved_here = read_events(&op.dir).is_ok_and(|events| {
        events.iter().any(|e| {
            e.target == "generation" && e.event == EventKind::Done && e.phase != Phase::Recovering
        })
    });
    if !reserved_here {
        return;
    }
    let Ok(current) = host.current(op.plan.id()) else {
        return;
    };
    if current == Some(op.plan.fixed.to_generation) {
        return;
    }
    if let Ok(dir) = host.generation(op.plan.id(), op.plan.fixed.to_generation)
        && dir.exists()
        && fs::remove_dir_all(&dir).is_ok()
        && let Some(parent) = dir.parent()
    {
        let _ = File::open(parent).and_then(|d| d.sync_all());
    }
}

fn sync_tree(path: &Path) -> Result<(), E> {
    use rustix::fs::{Mode, OFlags, fsync, open};
    let meta = fs::symlink_metadata(path).map_err(Failure::io)?;
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    if meta.is_dir() {
        for entry in fs::read_dir(path).map_err(Failure::io)? {
            let entry = entry.map_err(Failure::io)?;
            sync_tree(&entry.path())?;
        }
        let fd = open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(Failure::io)?;
        fsync(&fd).map_err(Failure::io)?;
    } else if meta.is_file() {
        let fd = open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(Failure::io)?;
        fsync(&fd).map_err(Failure::io)?;
    }
    Ok(())
}

fn perform(host: &Host, op: &mut Operation) -> Result<(), E> {
    op.phase(State::Running, Phase::Preflight)?;
    if workers(host)?
        .iter()
        .any(|(_, p)| p.operation_id != op.status.operation_id && p.state == State::NeedsRecovery)
    {
        return Err(Failure::invalid("another operation requires recovery"));
    }
    let (plan, checked, mut target) = op.plan.reload(host, false)?;
    if let Some(n) = plan.fixed.from_generation {
        verify_roots(host, plan.id(), n, &env::manifest(host, plan.id(), n)?)?;
    }
    let mut generation = PathBuf::new();
    op.action("generation", || {
        generation = env::reserve(host, &plan)?;
        Ok(())
    })?;
    op.phase(State::Running, Phase::Fetching)?;
    if plan.kind == PlanKind::Apply {
        let mut avoided = vec![];
        let acquired = op.action("closure", || {
            if checked.declaration.profile.store_backend == Backend::VugOwned {
                host.init_store()?;
            }
            host::pin_objects(
                host,
                &checked,
                &plan.fixed.acquisition,
                &generation.join("roots"),
                &mut avoided,
            )
        });
        op.status.avoided_local_builds = avoided;
        acquired?;
        op.action("generation-contents", || {
            prepare(host, &checked, &target, &generation)
        })?;
    }
    verify_roots(host, plan.id(), plan.fixed.to_generation, &target)?;
    let written = env::manifest(host, plan.id(), plan.fixed.to_generation)?;
    if let Some(name) = written.edited.keys().next() {
        return Err(Failure::edited(name, &written.files[name]));
    }
    op.action("credentials-preflight", || {
        crate::environment::credentials::preflight(
            host,
            &checked.trust,
            &target,
            plan.fixed.to_generation,
        )
    })?;
    op.phase(State::Running, Phase::Prepared)?;
    op.phase(State::Running, Phase::Rechecking)?;
    op.plan.reload(host, plan.kind == PlanKind::Apply)?;
    if plan.kind == PlanKind::Apply
        && let Some(pending) = &mut target.pending_login
    {
        pending.enqueued = Some(Stamp::now()?);
        op.action("login-deferral", || {
            env::save_read_only(
                &generation.join("manifest.json"),
                &serde_json::to_vec(&target).map_err(Failure::io)?,
            )
        })?;
    }
    op.phase(State::Running, Phase::Switching)?;
    op.action("current", || switch_current(host, &plan, false))?;
    if let Some(before) = &plan.fixed.stable_current
        && before.leaf != plan.stable_target()
    {
        op.action("stable-current", || switch_stable(host, &plan, false))?;
    }
    for file in &plan.fixed.files {
        if file.before.leaf == file.after {
            continue;
        }
        op.action(&format!("file:{}", file.path), || {
            files::switch(
                host.root(file.root),
                &file.path,
                &file.before.leaf,
                &file.after,
                &file.before.parents,
            )
        })?;
    }
    op.phase(State::Running, Phase::UnitActions)?;
    for unit in &plan.fixed.units {
        if unit.before.leaf == unit.after {
            continue;
        }
        op.action(&format!("unit:{}", unit.name), || {
            files::switch(
                host.unit_root(),
                &host.unit_path(&unit.name),
                &unit.before.leaf,
                &unit.after,
                &unit.before.parents,
            )
        })?;
    }
    if plan
        .fixed
        .units
        .iter()
        .any(|unit| unit.before.leaf != unit.after)
    {
        op.action("daemon-reload", || {
            host::systemctl(&["daemon-reload"]).map(|_| ())
        })?;
    }
    let protected = units::protected_units(&checked.trust, plan_protected(&plan.fixed.units));
    for (i, unit) in plan.fixed.units.iter().enumerate() {
        if unit.after == unit.before.leaf && !unit.action.job().is_some() {
            continue;
        }
        let result = if unit.action.job().is_some() {
            op.job(host, unit, &protected)
        } else {
            Ok(())
        };
        op.status.units[i].result = if result.is_ok() {
            Outcome::Done
        } else {
            Outcome::Failed
        };
        op.snapshot()?;
        result?;
    }
    Ok(())
}

fn prepare(host: &Host, checked: &Checked, target: &Manifest, dir: &Path) -> Result<(), E> {
    files::private_dir(&dir.join("files"), host.uid, true)?;
    files::private_dir(&dir.join("units"), host.uid, true)?;
    files::private_dir(&dir.join("bin"), host.uid, true)?;
    for (path, bytes) in &checked.file_data {
        let destination = dir.join("files").join(path);
        fs::create_dir_all(destination.parent().unwrap()).map_err(Failure::io)?;
        let writable = target
            .declaration
            .dotfiles
            .get(path)
            .is_none_or(|file| file.text.is_some());
        env::save_dotfile(&destination, bytes, writable)?;
    }
    if !target.declaration.secrets.is_empty() {
        let encrypted = dir.join("encrypted");
        files::private_dir(&encrypted, host.uid, true)?;
        for (id, secret) in &target.declaration.secrets {
            env::save_read_only(
                &encrypted.join(format!("{id}.yaml")),
                &checked.data[&secret.sops_file],
            )?;
        }
    }
    for (name, unit) in &target.units {
        if unit.path == dir.join("units").join(name) {
            env::save_read_only(&unit.path, unit.config.as_bytes())?;
            if let Some(support) = &unit.credential_unit {
                env::save_read_only(&support.path, support.config.as_bytes())?;
            }
        }
    }
    let backend = target.declaration.profile.store_backend;
    for attribute in target.lock.attributes.values() {
        for output in attribute.outputs.values() {
            let logical = Path::new(&output.store_path);
            let physical = actual_store(host, backend, logical);
            let source = physical.join("bin");
            let entries = match fs::read_dir(&source) {
                Ok(entries) => entries,
                Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                    continue;
                }
                Err(e) => return Err(Failure::io(e)),
            };
            for entry in entries {
                let entry = entry.map_err(Failure::io)?;
                let metadata = match fs::metadata(entry.path()) {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == ErrorKind::NotFound => {
                        // Private-store outputs can contain absolute links to other locked outputs.
                        let resolved = fs::read_link(entry.path()).map_err(Failure::io)?;
                        if backend != Backend::VugOwned || !resolved.starts_with("/nix/store") {
                            continue;
                        }
                        let relative = resolved.strip_prefix("/nix/store").unwrap();
                        fs::metadata(host.store.join(relative)).map_err(Failure::io)?
                    }
                    Err(error) => return Err(Failure::io(error)),
                };
                if !metadata.is_file() || metadata.mode() & 0o111 == 0 {
                    continue;
                }
                let filename = entry.file_name();
                let destination = dir.join("bin").join(&filename);
                let path = logical.join("bin").join(&filename);
                match std::os::unix::fs::symlink(&path, &destination) {
                    Ok(()) => (),
                    Err(e)
                        if e.kind() == ErrorKind::AlreadyExists
                            && fs::read_link(&destination).ok().as_ref() == Some(&path) => {}
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                        return Err(Failure::invalid("duplicate program in generation PATH"));
                    }
                    Err(e) => return Err(Failure::io(e)),
                }
            }
        }
    }
    for entry in target.declaration.desktop_entries.values() {
        let expected = Path::new(target.lock.output(&entry.package, &entry.output))
            .join("bin")
            .join(entry.program());
        if fs::read_link(dir.join("bin").join(entry.program()))
            .ok()
            .as_ref()
            != Some(&expected)
        {
            return Err(Failure::invalid(format!(
                "desktop executable missing: {}",
                entry.executable
            )));
        }
    }
    env::save_read_only(
        &dir.join("manifest.json"),
        &serde_json::to_vec(target).map_err(Failure::io)?,
    )?;
    sync_tree(dir)?;
    if let Some(parent) = dir.parent() {
        File::open(parent)
            .and_then(|d| d.sync_all())
            .map_err(Failure::io)?;
    }
    Ok(())
}

pub fn actual_store(host: &Host, backend: Backend, logical: &Path) -> PathBuf {
    if backend == Backend::NixDaemon {
        logical.to_owned()
    } else {
        host.store.join(logical.file_name().unwrap())
    }
}

pub fn verify_roots(host: &Host, profile: &str, n: u64, manifest: &Manifest) -> Result<(), E> {
    let roots = host.generation(profile, n)?.join("roots");
    let expected: BTreeSet<_> = manifest
        .lock
        .closure
        .keys()
        .map(|p| {
            actual_store(
                host,
                manifest.declaration.profile.store_backend,
                Path::new(p),
            )
        })
        .collect();
    let found: BTreeSet<_> = fs::read_dir(roots)
        .map_err(|error| {
            if error.kind() == ErrorKind::NotFound {
                Failure::preconditions("generation roots are absent")
            } else {
                Failure::io(error)
            }
        })?
        .map(|entry| entry.and_then(|e| fs::read_link(e.path())))
        .collect::<Result<_, _>>()
        .map_err(Failure::io)?;
    if found != expected
        || !expected
            .iter()
            .all(|root| root.exists() || fs::symlink_metadata(root).is_ok())
    {
        return Err(Failure::preconditions(
            "generation roots are absent or do not match the lock",
        ));
    }
    Ok(())
}

/// Confirms that the nix-daemon registered every generation root as an indirect GC root.
pub fn verify_daemon_roots(host: &Host, profile: &str, n: u64, auto: &Path) -> Result<(), E> {
    let roots = host.generation(profile, n)?.join("roots");
    let registered: BTreeSet<PathBuf> = fs::read_dir(auto)
        .map_err(Failure::io)?
        .filter_map(|entry| entry.ok().and_then(|e| fs::read_link(e.path()).ok()))
        .collect();
    for entry in fs::read_dir(&roots).map_err(Failure::io)? {
        let pin = entry.map_err(Failure::io)?.path();
        if !registered.contains(&pin) {
            return Err(Failure::preconditions(format!(
                "{} is not registered with the nix-daemon",
                pin.display()
            )));
        }
    }
    Ok(())
}

fn switch_current(host: &Host, plan: &Plan, reverse: bool) -> Result<(), E> {
    let dir = host.profile(plan.id())?;
    let leaf = |n: Option<u64>| {
        n.map_or(Leaf::Missing, |n| {
            Leaf::Symlink(format!("generations/{n}").into())
        })
    };
    let mut before = leaf(plan.fixed.from_generation);
    let mut after = leaf(Some(plan.fixed.to_generation));
    if reverse {
        std::mem::swap(&mut before, &mut after);
    }
    let actual = files::snapshot(&dir, "current")?;
    if reverse && actual.leaf == after {
        return Ok(());
    }
    files::switch(&dir, "current", &before, &after, &actual.parents)
}

fn switch_stable(host: &Host, plan: &Plan, reverse: bool) -> Result<(), E> {
    let original = &plan.fixed.stable_current.as_ref().unwrap().leaf;
    let target = plan.stable_target();
    let (before, after) = if reverse {
        (&target, original)
    } else {
        (original, &target)
    };
    let actual = files::snapshot(&host.state, "current")?;
    if reverse && !actual.backup && actual.leaf == *after {
        return Ok(());
    }
    files::switch(&host.state, "current", before, after, &actual.parents)
}

fn restore(host: &Host, op: &mut Operation) -> Result<(), E> {
    let events = read_events(&op.dir)?;
    let attempted = |target: &str| {
        events
            .iter()
            .rev()
            .find(|e| e.target == target && e.phase != Phase::Recovering)
            .is_some_and(|e| e.event != EventKind::Error || e.code.as_deref() == Some("IO_ERROR"))
    };
    let plan = op.plan.clone();
    let reverse = |root: LinkRoot,
                   path: &str,
                   previous: &files::Snapshot,
                   proposed: &Leaf|
     -> Result<(), E> {
        let root = host.root(root);
        let actual = files::snapshot(root, path)?;
        if (actual.leaf == previous.leaf && !actual.backup) || actual.leaf != *proposed {
            return Ok(());
        }
        files::switch(root, path, proposed, &previous.leaf, &previous.parents)
    };
    for unit in plan.fixed.units.iter().rev() {
        let target = format!("unit:{}", unit.name);
        if attempted(&target) {
            op.action(&target, || {
                reverse(
                    host.units.root,
                    &host.unit_path(&unit.name),
                    &unit.before,
                    &unit.after,
                )
            })?;
        }
    }
    for file in plan.fixed.files.iter().rev() {
        let target = format!("file:{}", file.path);
        if attempted(&target) {
            op.action(&target, || {
                reverse(file.root, &file.path, &file.before, &file.after)
            })?;
        }
    }
    let started = |target: &str| {
        events
            .iter()
            .any(|e| e.target == target && e.phase != Phase::Recovering)
    };
    for unit in &plan.fixed.units {
        if started(&format!("unit:{}", unit.name)) {
            files::remove_created_parents(
                host.unit_root(),
                &host.unit_path(&unit.name),
                &unit.before,
            )?;
        }
    }
    for file in &plan.fixed.files {
        if started(&format!("file:{}", file.path)) {
            files::remove_created_parents(host.root(file.root), &file.path, &file.before)?;
        }
    }
    if attempted("stable-current") {
        op.action("stable-current", || switch_stable(host, &plan, true))?;
    }
    if attempted("current") {
        op.action("current", || switch_current(host, &plan, true))?;
    }
    if attempted("daemon-reload")
        || plan
            .fixed
            .units
            .iter()
            .any(|unit| attempted(&format!("unit:{}", unit.name)))
    {
        op.action("daemon-reload", || {
            host::systemctl(&["daemon-reload"]).map(|_| ())
        })?;
    }
    restore_jobs(host, op, &events)
}

fn restore_jobs(host: &Host, op: &mut Operation, events: &[Event]) -> Result<(), E> {
    let plan = op.plan.clone();
    let boot = boot_id()?;
    let mut uncertain = false;
    for unit in plan
        .fixed
        .units
        .iter()
        .rev()
        .filter(|u| u.action.job().is_some())
    {
        let target = format!("job:{}", unit.name);
        let latest = |recovering| {
            events.iter().rev().find(|event| {
                event.target == target && (event.phase == Phase::Recovering) == recovering
            })
        };
        let Some(forward) = latest(false) else {
            continue;
        };
        let state = UnitState::fetch(&unit.name)?;
        if let Some(undo) = latest(true) {
            uncertain |= !undo.unit.as_ref().is_some_and(|s| s.matches(&state, &boot));
            continue;
        }
        if forward.event == EventKind::Error
            && same_activity(&state, &unit.active_state, &unit.invocation)
        {
            continue;
        }
        if !forward
            .unit
            .as_ref()
            .is_some_and(|s| s.matches(&state, &boot))
        {
            uncertain = true;
            continue;
        }
        let trust = crate::environment::lock::Trust::load(&host.trust, host.uid)
            .map_err(Failure::invalid)?;
        if (unit.name == "tmux-server.service" || trust.protected_units.contains(&unit.name))
            && !plan.fixed.allow_protected.contains(&unit.name)
        {
            uncertain = true;
            continue;
        }
        let mut undo = unit.clone();
        undo.action = match unit.action {
            UnitAction::Start if !state.active()? => continue,
            UnitAction::Start => UnitAction::Stop,
            UnitAction::Stop => UnitAction::Start,
            UnitAction::Reload if !state.active()? || state.get("CanReload") != "yes" => {
                uncertain = true;
                continue;
            }
            action => action,
        };
        undo.after = unit.before.leaf.clone();
        undo.active_state = state.get("ActiveState").into();
        undo.invocation = state.get("InvocationID").into();
        undo.credential_unit = plan
            .fixed
            .from_generation
            .map(|n| env::manifest(host, plan.id(), n))
            .transpose()?
            .and_then(|prior| prior.units.get(&unit.name)?.credential_unit.clone());
        let protected = units::protected_units(&trust, plan_protected(&plan.fixed.units));
        op.job(host, &undo, &protected)?;
    }
    if uncertain {
        return Err(Failure::io(
            "unit state changed or job outcome is uncertain; inspect the unit before retrying",
        ));
    }
    Ok(())
}

/// The operation that made the current generation active, whose origin is the
/// generation to return to.
fn activating<'a>(
    operations: impl DoubleEndedIterator<Item = &'a Status>,
    current: Option<u64>,
) -> Option<&'a Status> {
    operations
        .rev()
        .find(|op| op.state == State::Succeeded && current == Some(op.to_generation))
}

pub fn needed_generations(host: &Host, profile: &str) -> Result<BTreeSet<u64>, E> {
    let current = host.current(profile)?;
    let operations = profile_operations(host, profile)?;
    let mut keep: BTreeSet<u64> = current.into_iter().collect();
    if let Some(op) = activating(operations.iter().map(|(_, s)| s), current) {
        keep.extend(op.from_generation);
    }
    for (_, op) in operations {
        if !op.settled() {
            keep.extend(op.from_generation);
            keep.insert(op.to_generation);
        }
    }
    Ok(keep)
}

fn profile_operations(host: &Host, profile: &str) -> Result<Vec<(PathBuf, Status)>, E> {
    let mut operations = workers(host)?;
    operations.retain(|(_, op)| op.profile == profile);
    Ok(operations)
}

/// Lists the settled operations of `profile` beyond the `keep` most recent
/// ones and removes them when `apply` is set. Operations that are running,
/// need recovery or made the current generation active always stay.
pub fn prune_operations(
    host: &Host,
    profile: &str,
    keep: usize,
    apply: bool,
) -> Result<Vec<String>, E> {
    let operations = profile_operations(host, profile)?;
    let current = host.current(profile)?;
    let activating =
        activating(operations.iter().map(|(_, s)| s), current).map(|op| op.operation_id.clone());
    let mut removed = vec![];
    for (dir, op) in operations
        .iter()
        .rev()
        .filter(|(_, op)| op.settled())
        .skip(keep)
        .filter(|(_, op)| Some(&op.operation_id) != activating.as_ref())
    {
        if apply {
            fs::remove_dir_all(dir).map_err(Failure::io)?;
        }
        removed.push(op.operation_id.clone());
    }
    if apply && !removed.is_empty() {
        File::open(host.state.join("operations"))
            .and_then(|d| d.sync_all())
            .map_err(Failure::io)?;
    }
    removed.reverse();
    Ok(removed)
}

fn plan_protected(plans: &[units::UnitPlan]) -> impl Iterator<Item = &str> {
    plans
        .iter()
        .filter(|u| u.protected)
        .map(|u| u.name.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_events_discards_only_an_incomplete_or_corrupt_final_line() {
        let dir = tempfile::tempdir().unwrap();
        let line1 = r#"{"seq":1,"at":"2026-12-22T00:00:00Z","phase":"switching","event":"intent","target":"current","code":null}"#;
        let line2 = r#"{"seq":2,"at":"2026-12-22T00:00:01Z","phase":"switching","event":"done","target":"current","code":null}"#;

        fs::write(
            dir.path().join("events.jsonl"),
            format!("{line1}\n{line2}\n{{\"seq\":3,\"at\":"),
        )
        .unwrap();
        let events = read_events(dir.path()).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].seq, 1);
        assert_eq!(events[1].seq, 2);

        fs::write(
            dir.path().join("events.jsonl"),
            format!("{line1}\n{line2}\n{{\"seq\":3,\"corrupt\n"),
        )
        .unwrap();
        let events = read_events(dir.path()).unwrap();
        assert_eq!(events.len(), 2);

        fs::write(
            dir.path().join("events.jsonl"),
            format!("{{\"seq\":1,\"corrupt\n{line2}\n"),
        )
        .unwrap();
        assert!(read_events(dir.path()).is_err());
    }
}
