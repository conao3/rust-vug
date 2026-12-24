use std::io;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Stdio};

use vug::starlark::{self, Context, Evaluation};

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn declaration(path: &Path, context: &Context) -> Result<Evaluation, String> {
    invoke(|c| {
        c.arg("declaration")
            .arg(path)
            .args([&context.host, &context.user, &context.system])
    })
}

#[cfg(test)]
pub use starlark::record;

#[cfg(not(test))]
pub fn record(
    root: &Path,
    package: &Path,
    path: &Path,
    symbol: &str,
) -> Result<Evaluation, String> {
    invoke(|c| c.arg("record").arg(root).arg(package).arg(path).arg(symbol))
}

fn invoke(args: impl FnOnce(&mut Command) -> &mut Command) -> Result<Evaluation, String> {
    let mut command = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
    args(command.arg("__evaluate-starlark"));
    command.env_clear().stdin(Stdio::null());
    // Also bound native builtins, parser allocations and single oversized allocations.
    unsafe {
        command.pre_exec(apply_limits);
    }
    let output = command
        .output()
        .map_err(|e| format!("cannot run Starlark evaluator: {e}"))?;
    if output.status.success() {
        serde_json::from_slice(&output.stdout)
            .map_err(|e| format!("invalid Starlark evaluator response: {e}"))
    } else if let Some(signal) = output.status.signal() {
        Err(format!(
            "Starlark evaluation stopped (resource limit or signal {signal})"
        ))
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

fn apply_limits() -> io::Result<()> {
    for (resource, value) in [
        (libc::RLIMIT_AS, 256 * 1024 * 1024),
        (libc::RLIMIT_CPU, 5),
        (libc::RLIMIT_CORE, 0),
    ] {
        let mut old = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if unsafe { libc::getrlimit(resource, &mut old) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let value = value.min(old.rlim_cur).min(old.rlim_max);
        let limit = libc::rlimit {
            rlim_cur: value,
            rlim_max: value,
        };
        if unsafe { libc::setrlimit(resource, &limit) } != 0 {
            // macOS can refuse an address-space limit below what the system
            // libraries already map; the CPU limit still applies.
            if cfg!(target_os = "macos") && resource == libc::RLIMIT_AS {
                continue;
            }
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub fn worker() -> Result<(), String> {
    apply_limits().map_err(|e| e.to_string())?;
    let args: Vec<_> = std::env::args_os().skip(2).collect();
    let text = |i: usize| {
        args[i]
            .to_str()
            .ok_or("expected a UTF-8 argument".to_owned())
    };
    let result = match args.first().and_then(|s| s.to_str()) {
        Some("declaration") if args.len() == 5 => starlark::declaration(
            Path::new(&args[1]),
            &Context {
                host: text(2)?.to_owned(),
                user: text(3)?.to_owned(),
                system: text(4)?.to_owned(),
            },
        ),
        Some("record") if args.len() == 5 => starlark::record(
            Path::new(&args[1]),
            Path::new(&args[2]),
            Path::new(&args[3]),
            text(4)?,
        ),
        _ => return Err("invalid Starlark worker arguments".into()),
    }?;
    serde_json::to_writer(io::stdout().lock(), &result).map_err(|e| e.to_string())
}
