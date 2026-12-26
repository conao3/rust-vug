use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use vug::declaration::{Backend, RestartPolicy};
use zbus::blocking::{Connection, Proxy, connection::Builder};
use zbus::zvariant::OwnedObjectPath;

use crate::environment::operation;
use crate::environment::units::{self, ManagedUnit};
use crate::environment::{self as env, Checked, E, Failure, Host, Inputs};

const SERVICE: &str = "org.freedesktop.login1";
const OBJECT: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";
const SESSION: &str = "org.freedesktop.login1.Session";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    boot: String,
    micros: u64,
}

impl Stamp {
    pub fn now() -> Result<Self, E> {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) } != 0 {
            return Err(Failure::io(std::io::Error::last_os_error()));
        }
        Ok(Self {
            boot: operation::boot_id()?,
            micros: time.tv_sec as u64 * 1_000_000 + time.tv_nsec as u64 / 1_000,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    id: String,
    uid: u32,
    stamp: Stamp,
}

impl Session {
    fn is_newer_than(&self, stamp: &Stamp) -> bool {
        self.stamp.boot != stamp.boot || self.stamp.micros > stamp.micros
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Pending {
    pub inputs: Inputs,
    pub input_digest: String,
    pub names: BTreeSet<String>,
    pub enqueued: Option<Stamp>,
}

impl Pending {
    pub fn accepts(&self, session: &Session) -> bool {
        self.enqueued
            .as_ref()
            .is_some_and(|stamp| session.is_newer_than(stamp))
    }
}

pub fn watcher_name(profile: &str) -> String {
    format!(
        "vug-login-{}.service",
        vug::starlark::sha256(profile.as_bytes())
    )
}

pub fn watcher(host: &Host, checked: &Checked, generation: u64) -> Result<ManagedUnit, E> {
    let profile = &checked.declaration.profile;
    let name = watcher_name(&profile.id);
    let fixed = &checked.lock.runtime["vug"];
    let start = vec![
        format!("{}/{}", fixed.store_path, fixed.executable),
        "__home-login-watch".into(),
        profile.id.clone(),
    ];
    let mut config = format!(
        "[Service]\nType=exec\nRestart=always\nRestartSec=5s\nUMask=0077\nLimitCORE=0\nExecStart={}\n",
        units::exec(&start),
    );
    units::fixed_environment(host, &mut config)?;
    if profile.store_backend == Backend::VugOwned {
        units::bind_outputs(host, checked, vec![&fixed.store_path], &mut config)?;
    }
    Ok(ManagedUnit {
        generation,
        path: host
            .generation(&profile.id, generation)?
            .join("units")
            .join(name),
        config,
        start,
        reload: vec![],
        credentials: vec![],
        credential_unit: None,
        credential_digest: None,
        policy: RestartPolicy::Restart,
        protected: false,
        timer: None,
    })
}

fn connection() -> Result<Connection, E> {
    Builder::address("unix:path=/run/dbus/system_bus_socket")
        .and_then(|b| b.method_timeout(std::time::Duration::from_secs(5)).build())
        .map_err(Failure::io)
}

fn manager(bus: &Connection) -> Result<Proxy<'_>, E> {
    Proxy::new(bus, SERVICE, OBJECT, MANAGER).map_err(Failure::io)
}

fn validate(
    bus: &Connection,
    manager: &Proxy<'_>,
    id: &str,
    uid: u32,
) -> Result<Option<Session>, E> {
    if !valid_id(id) {
        return Ok(None);
    }
    let path: OwnedObjectPath = manager.call("GetSession", &(id,)).map_err(Failure::io)?;
    let proxy = Proxy::new(bus, SERVICE, path, SESSION).map_err(Failure::io)?;
    let actual: String = proxy.get_property("Id").map_err(Failure::io)?;
    let (owner, _): (u32, OwnedObjectPath) = proxy.get_property("User").map_err(Failure::io)?;
    let class: String = proxy.get_property("Class").map_err(Failure::io)?;
    let micros = proxy
        .get_property("TimestampMonotonic")
        .map_err(Failure::io)?;
    let now = Stamp::now()?;
    session(id, &actual, uid, owner, &class, micros, now)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn session(
    id: &str,
    actual: &str,
    uid: u32,
    owner: u32,
    class: &str,
    micros: u64,
    now: Stamp,
) -> Result<Option<Session>, E> {
    if !valid_id(id)
        || actual != id
        || owner != uid
        || micros == 0
        || !matches!(
            class,
            "user" | "user-early" | "user-light" | "user-early-light"
        )
    {
        return Ok(None);
    }
    if micros > now.micros {
        return Err(Failure::invalid("login1 reported a future timestamp"));
    }
    Ok(Some(Session {
        id: actual.into(),
        uid,
        stamp: Stamp {
            boot: now.boot,
            micros,
        },
    }))
}

pub fn revalidate(host: &Host, session: &Session) -> Result<(), E> {
    let bus = connection()?;
    if validate(&bus, &manager(&bus)?, &session.id, host.uid)?.as_ref() != Some(session) {
        return Err(Failure::preconditions("login1 session or UID changed"));
    }
    Ok(())
}

/// Follows the user's logins until one fails to apply its deferred units, and
/// returns that operation's exit code. systemd restarts the watcher, and a
/// claimed login is not applied twice.
pub fn watch(host: &Host, profile: &str) -> Result<i32, E> {
    host.profile(profile)?;
    let bus = connection()?;
    let manager = manager(&bus)?;
    let events = manager.receive_signal("SessionNew").map_err(Failure::io)?;
    let process = |id: &str| -> i32 {
        validate(&bus, &manager, id, host.uid)
            .and_then(|session| match session {
                Some(session) => operation::login(host, profile, &session),
                None => Ok(0),
            })
            .unwrap_or_else(|error| {
                eprintln!("deferred login application: {}", error.message);
                0
            })
    };
    type LoginRow = (String, u32, String, String, OwnedObjectPath);
    let existing: Vec<LoginRow> = manager.call("ListSessions", &()).map_err(Failure::io)?;
    for (id, uid, _, _, _) in existing {
        if uid == host.uid {
            let code = process(&id);
            if code != 0 {
                return Ok(code);
            }
        }
    }
    for message in events {
        if let Ok((id, _)) = message.body().deserialize::<(String, OwnedObjectPath)>() {
            let code = process(&id);
            if code != 0 {
                return Ok(code);
            }
        }
    }
    Err(Failure::io("login1 signal stream ended"))
}

pub fn claim(host: &Host, profile: &str, session: &Session) -> Result<bool, E> {
    let receipt = host.profile(profile)?.join("last-login.json");
    match std::fs::symlink_metadata(&receipt) {
        Ok(_) => match env::read_json::<Session>(&receipt) {
            Ok(previous) if !session.is_newer_than(&previous.stamp) => return Ok(false),
            Ok(_) => (),
            Err(err) if err.code == "INVALID_INPUT" => {
                eprintln!(
                    "ignoring corrupt login receipt {}: {}",
                    receipt.display(),
                    err.message
                );
            }
            Err(err) => return Err(err),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(Failure::io(e)),
    }
    env::save_json(&receipt, session)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_must_follow_the_deferral_or_be_from_a_new_boot() {
        let stamp = Stamp {
            boot: "boot-a".into(),
            micros: 50,
        };
        let mut session = Session {
            id: "c1".into(),
            uid: 1000,
            stamp: stamp.clone(),
        };
        assert!(!session.is_newer_than(&stamp));
        session.stamp.micros = 49;
        assert!(!session.is_newer_than(&stamp));
        session.stamp.micros = 51;
        assert!(session.is_newer_than(&stamp));
        session.stamp.boot = "boot-b".into();
        session.stamp.micros = 1;
        assert!(session.is_newer_than(&stamp));
    }

    #[test]
    fn login_requires_a_valid_session_id_uid_and_login_class() {
        let now = Stamp {
            boot: "boot-a".into(),
            micros: 123,
        };
        let check = |id, actual, uid, class, micros| {
            session(id, actual, 1000, uid, class, micros, now.clone())
        };
        assert!(check("c1", "c1", 1000, "user", 120).unwrap().is_some());
        assert!(check("c1", "c2", 1000, "user", 120).unwrap().is_none());
        assert!(check("c1", "c1", 1001, "user", 120).unwrap().is_none());
        assert!(check("c1", "c1", 1000, "manager", 120).unwrap().is_none());
        assert!(
            check("../c1", "../c1", 1000, "user", 120)
                .unwrap()
                .is_none()
        );
        assert!(check("c1", "c1", 1000, "user", 124).is_err());
    }

    #[test]
    fn a_login_receipt_survives_watcher_restarts() {
        let root = tempfile::tempdir().unwrap();
        let host = Host {
            uid: 1000,
            ctx: vug::starlark::Context {
                host: "fixture".into(),
                user: "fixture".into(),
                system: "x86_64-linux".into(),
            },
            home: root.path().into(),
            config: root.path().into(),
            units: crate::environment::UnitDir {
                root: crate::environment::LinkRoot::Home,
                path: ".config/systemd/user".into(),
            },
            state: root.path().into(),
            store: root.path().into(),
            trust: root.path().into(),
        };
        std::fs::create_dir_all(host.profile("fixture").unwrap()).unwrap();
        let make_session = |micros| Session {
            id: "c1".into(),
            uid: 1000,
            stamp: Stamp {
                boot: "boot-a".into(),
                micros,
            },
        };
        assert!(claim(&host, "fixture", &make_session(5)).unwrap());
        assert!(!claim(&host, "fixture", &make_session(5)).unwrap());
        assert!(!claim(&host, "fixture", &make_session(4)).unwrap());
        assert!(claim(&host, "fixture", &make_session(6)).unwrap());
    }
}
