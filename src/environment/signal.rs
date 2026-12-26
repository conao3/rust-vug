//! Delivers a reload signal to the main process of a managed unit.

use std::fs;

use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use vug::declaration::{ReloadSignal, unit_name};

use super::{E, Failure};

/// Sends `signal` to process `pid`. With `unit`, the process must be in that
/// unit's control group. The pidfd is opened first, so a PID that is reused
/// after the check never receives the signal.
pub fn deliver(signal: ReloadSignal, pid: i32, unit: Option<&str>) -> Result<(), E> {
    let id = Pid::from_raw(pid).ok_or_else(|| Failure::invalid("invalid process ID"))?;
    let process = pidfd_open(id, PidfdFlags::empty()).map_err(Failure::io)?;
    if let Some(unit) = unit {
        if !unit_name(unit) {
            return Err(Failure::invalid("--unit must name a managed vug service"));
        }
        let groups = fs::read_to_string(format!("/proc/{pid}/cgroup")).map_err(Failure::io)?;
        if !in_unit(&groups, unit) {
            return Err(Failure::invalid(format!(
                "process {pid} is not in the control group of {unit}"
            )));
        }
    }
    let signal = match signal {
        ReloadSignal::Hup => Signal::HUP,
        ReloadSignal::Usr1 => Signal::USR1,
        ReloadSignal::Usr2 => Signal::USR2,
    };
    pidfd_send_signal(process, signal).map_err(Failure::io)
}

/// Whether `/proc/PID/cgroup` places the process in `unit` or below it, in the
/// unified hierarchy or in systemd's named one.
fn in_unit(groups: &str, unit: &str) -> bool {
    groups.lines().any(|line| {
        let mut fields = line.splitn(3, ':');
        let (Some(_), Some(controllers), Some(path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            return false;
        };
        matches!(controllers, "" | "name=systemd") && path.split('/').any(|name| name == unit)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn membership_needs_the_unit_as_a_whole_path_component() {
        let slice = "/user.slice/user-1000.slice/user@1000.service/app.slice";
        for groups in [
            format!("0::{slice}/vug-demo.service\n"),
            format!("0::{slice}/vug-demo.service/payload\n"),
            format!("4:memory:/\n1:name=systemd:{slice}/vug-demo.service\n0::/\n"),
        ] {
            assert!(in_unit(&groups, "vug-demo.service"), "{groups}");
        }
        for groups in [
            format!("0::{slice}/vug-other.service\n"),
            format!("0::{slice}/vug-demo.service.d\n"),
            "4:memory:/vug-demo.service\n0::/\n".to_owned(),
            String::new(),
        ] {
            assert!(!in_unit(&groups, "vug-demo.service"), "{groups}");
        }
    }

    #[test]
    fn a_process_outside_the_unit_is_refused() {
        let error = deliver(
            ReloadSignal::Usr1,
            std::process::id() as i32,
            Some("vug-demo.service"),
        )
        .unwrap_err();
        assert!(error.message.contains("control group"), "{}", error.message);
        for unit in ["dbus.service", "vug-demo.timer", ""] {
            assert!(deliver(ReloadSignal::Usr1, 1, Some(unit)).is_err());
        }
    }
}
