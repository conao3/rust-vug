#[cfg(target_os = "linux")]
mod environment;
#[cfg(target_os = "linux")]
mod environment_abi;
#[cfg(target_os = "linux")]
mod environment_cli;
#[cfg(target_os = "linux")]
mod environment_credentials;
#[cfg(target_os = "linux")]
mod environment_fhs;
#[cfg(target_os = "linux")]
mod environment_files;
#[cfg(target_os = "linux")]
mod environment_host;
#[cfg(target_os = "linux")]
mod environment_lock;
#[cfg(target_os = "linux")]
mod environment_login;
#[cfg(target_os = "linux")]
mod environment_operation;
#[cfg(target_os = "linux")]
mod environment_record;
#[cfg(target_os = "linux")]
mod environment_units;
mod evaluate;
mod merge;
#[cfg(target_os = "linux")]
mod observe_os;
mod provenance;
mod registry;
mod version;

use std::ffi::OsString;
use std::io::{Read as _, Write as _};
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde_json::json;
use version::model::Ordering;
#[cfg(target_os = "linux")]
use vug::declaration;
use vug::naming;

/// Declarative user environments from signed Nix closures.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Output format.
    #[arg(long, global = true, value_enum, default_value_t = Output::Json)]
    output: Output,
    /// Print the parsed inputs to stderr (version compare-versions only).
    #[arg(long, global = true, overrides_with = "no_debug")]
    debug: bool,
    /// Disable debug output (after --debug).
    #[arg(long, global = true, overrides_with = "debug")]
    no_debug: bool,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Clone, Copy, ValueEnum)]
enum Output {
    Json,
    Text,
    Table,
}

#[derive(Subcommand)]
enum Commands {
    /// Version handling.
    Version {
        #[command(subcommand)]
        command: VersionCommands,
    },
    /// Package records.
    Record {
        #[command(subcommand)]
        command: RecordCommands,
    },
    /// Produce a read-only Home plan and observe any OS change.
    #[cfg(target_os = "linux")]
    Plan(environment_cli::PlanArgs),
    /// Switch the OS when needed, then apply Home.
    #[cfg(target_os = "linux")]
    Switch(environment_cli::SwitchArgs),
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    Internal {
        #[command(subcommand)]
        command: InternalCommands,
    },
    /// User environment management.
    #[cfg(target_os = "linux")]
    Home {
        #[command(subcommand)]
        command: environment_cli::HomeCommands,
    },
    /// NixOS observation.
    #[cfg(target_os = "linux")]
    System {
        #[command(subcommand)]
        command: SystemCommands,
    },
    /// The user environment store.
    #[cfg(target_os = "linux")]
    Store {
        #[command(subcommand)]
        command: StoreCommands,
    },
}

#[cfg(target_os = "linux")]
#[derive(Subcommand)]
enum InternalCommands {
    Signal {
        #[arg(long, value_enum)]
        signal: declaration::ReloadSignal,
        #[arg(long, value_parser = clap::value_parser!(i32).range(1..))]
        pid: i32,
    },
}

#[cfg(target_os = "linux")]
#[derive(Subcommand)]
enum SystemCommands {
    /// Report the effects of a built NixOS candidate as JSON without switching.
    #[cfg(target_os = "linux")]
    ObserveOs {
        /// Absolute store path of the built NixOS toplevel.
        #[arg(long)]
        candidate: String,
        /// Run the candidate's privileged, allowlisted dry-activate action.
        #[arg(long)]
        dry_activate: bool,
    },
}

#[cfg(target_os = "linux")]
#[derive(Subcommand)]
enum StoreCommands {
    /// Collect unreferenced user environment generations and owned paths.
    Gc(environment_cli::GcArgs),
    /// Diagnose host prerequisites for user environments.
    Doctor(environment_cli::DoctorArgs),
}

#[derive(Subcommand)]
enum VersionCommands {
    /// Compare two version strings.
    CompareVersions(CompareArgs),
}

#[derive(Subcommand)]
enum RecordCommands {
    /// Check every record under DIR/packages.
    CheckTree(RootArgs),
    #[command(about = "Classify a candidate diff and compute a merge decision")]
    DecideMerge(MergeArgs),
    #[command(about = "Verify source URLs, hashes and patch provenance for a candidate tree")]
    VerifyProvenance(ProvenanceArgs),
    /// Evaluate vug.star and write the signed vug.lock (management CI).
    #[cfg(target_os = "linux")]
    Lock(environment_record::LockArgs),
}

#[derive(Args)]
struct ProvenanceArgs {
    #[arg(long, help = "Git repository containing the candidate objects")]
    root: PathBuf,
    #[arg(long, help = "Versioned JSON request (or file://PATH)")]
    input: String,
    #[arg(long, help = "Trusted JSON provenance policy (or file://PATH)")]
    policy: String,
    #[arg(long, help = "Write verified sources and patches by SHA-256")]
    source_cache_dir: Option<PathBuf>,
}

#[derive(Args)]
struct MergeArgs {
    #[arg(long, help = "Versioned JSON request (or file://PATH)")]
    input: String,
}

#[derive(Args)]
struct CompareArgs {
    /// Left-hand version string (or file://PATH).
    #[arg(long)]
    left: String,
    /// Right-hand version string (or file://PATH).
    #[arg(long)]
    right: String,
}

#[derive(Args)]
struct RootArgs {
    /// Repository root containing the packages directory.
    #[arg(long)]
    root: PathBuf,
    /// Include normalized records in the JSON report.
    #[arg(long)]
    evaluated: bool,
}

/// Options that consume their own value: a trailing `help` after one of these
/// is the value, not a help request.
const VALUE_OPTIONS: &[&str] = &[
    "--output",
    "--left",
    "--right",
    "--file",
    "--input",
    "--policy",
    "--root",
    "--keep",
    "--source-cache-dir",
    "--candidate",
    "--os-candidate",
    "--plan",
    "--lock",
    "--allow-protected",
    "--operation",
    "--profile",
    "--generation",
    "--command",
    "--signing-key",
    "--runtime",
    "--trust",
    "--host",
    "--user",
    "--registry",
    "--signal",
    "--pid",
];

/// A bare `help` at the end of the arguments asks for the help of the command
/// reached so far. clap only installs a `help` subcommand where a subcommand
/// exists, so translate it for leaf commands as well.
fn normalize_args(mut args: Vec<OsString>) -> Vec<OsString> {
    if args.last().is_some_and(|a| a == "help")
        && !args.iter().any(|arg| arg == "--")
        && args
            .get(args.len().saturating_sub(2))
            .is_none_or(|a| !VALUE_OPTIONS.iter().any(|option| a == *option))
        && let Some(last) = args.last_mut()
    {
        *last = "--help".into();
    }
    args
}

fn resolve(value: &str) -> Result<String, String> {
    let Some(path) = value.strip_prefix("file://") else {
        return Ok(value.to_owned());
    };
    if path == "/dev/stdin" {
        let mut data = String::new();
        std::io::stdin()
            .read_to_string(&mut data)
            .map_err(|e| format!("{path}: {e}"))?;
        Ok(data)
    } else {
        std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))
    }
}

fn ordering_name(ordering: Ordering) -> &'static str {
    match ordering {
        Ordering::Lt => "Less",
        Ordering::Eq => "Equal",
        Ordering::Gt => "Greater",
    }
}

fn write_out(text: &str) -> Result<(), (i32, String)> {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    out.write_all(text.as_bytes())
        .and_then(|()| out.flush())
        .map_err(|e| (version::other_status(), e.to_string()))
}

fn print_json(value: &serde_json::Value) -> Result<(), (i32, String)> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|e| (version::other_status(), e.to_string()))?;
    write_out(&format!("{text}\n"))
}

fn run(cli: Cli) -> Result<i32, (i32, String)> {
    match &cli.command {
        Commands::Version { command } => {
            let VersionCommands::CompareVersions(args) = command;
            run_compare(&cli, args)
        }
        Commands::Record { command } => match command {
            RecordCommands::CheckTree(args) => run_check_tree(&cli, args),
            RecordCommands::DecideMerge(args) => run_decide_merge(&cli, args),
            RecordCommands::VerifyProvenance(args) => run_verify_provenance(&cli, args),
            #[cfg(target_os = "linux")]
            RecordCommands::Lock(args) => {
                print_environment(environment_record::lock_command(args), cli.output)
            }
        },
        #[cfg(target_os = "linux")]
        Commands::Plan(args) => print_environment(environment_cli::plan_command(args), cli.output),
        #[cfg(target_os = "linux")]
        Commands::Switch(args) => {
            print_environment(environment_cli::switch_command(args), cli.output)
        }
        #[cfg(target_os = "linux")]
        Commands::Internal {
            command: InternalCommands::Signal { signal, pid },
        } => {
            let signal = match signal {
                declaration::ReloadSignal::Hup => libc::SIGHUP,
                declaration::ReloadSignal::Usr1 => libc::SIGUSR1,
                declaration::ReloadSignal::Usr2 => libc::SIGUSR2,
            };
            if unsafe { libc::kill(*pid, signal) } == 0 {
                Ok(0)
            } else {
                Err((
                    version::other_status(),
                    std::io::Error::last_os_error().to_string(),
                ))
            }
        }
        #[cfg(target_os = "linux")]
        Commands::Home { command } => {
            print_environment(environment_cli::home_command(command), cli.output)
        }
        #[cfg(target_os = "linux")]
        Commands::System { command } => match command {
            SystemCommands::ObserveOs {
                candidate,
                dry_activate,
            } => {
                if !matches!(cli.output, Output::Json) {
                    return Err((
                        version::usage_status(),
                        "system observe-os only supports JSON output".to_owned(),
                    ));
                }
                let candidate = candidate.parse().map_err(input_failure)?;
                let (report, status) = observe_os::run(&candidate, *dry_activate)?;
                print_json(&report)?;
                Ok(status)
            }
        },
        #[cfg(target_os = "linux")]
        Commands::Store { command } => match command {
            StoreCommands::Gc(args) => {
                print_environment(environment_cli::gc_command(args), cli.output)
            }
            StoreCommands::Doctor(args) => {
                print_environment(environment_cli::doctor_command(args), cli.output)
            }
        },
    }
}

fn run_compare(cli: &Cli, args: &CompareArgs) -> Result<i32, (i32, String)> {
    let left = resolve(&args.left).map_err(|e| (version::failure_status(), e))?;
    let right = resolve(&args.right).map_err(|e| (version::failure_status(), e))?;
    let ordering = version::compare(&left, &right);
    if cli.debug {
        eprintln!("left={left:?} right={right:?} ordering={ordering:?}");
    }
    let name = ordering_name(ordering);
    match cli.output {
        Output::Json => print_json(&json!({ "Ordering": name })),
        Output::Text => write_out(&format!("{name}\n")),
        Output::Table => write_out(&format!("Ordering\n{name}\n")),
    }?;
    Ok(0)
}

fn run_decide_merge(cli: &Cli, args: &MergeArgs) -> Result<i32, (i32, String)> {
    let input = resolve(&args.input).map_err(|e| (version::failure_status(), e))?;
    let report = merge::evaluate(&input).map_err(|e| (version::failure_status(), e))?;
    match cli.output {
        Output::Json => {
            let value = serde_json::to_value(&report)
                .map_err(|e| (version::other_status(), e.to_string()))?;
            print_json(&value)
        }
        Output::Text => write_out(&format!("{}\n", report.decision)),
        Output::Table => write_out(&format!("Decision\n{}\n", report.decision)),
    }?;
    Ok(0)
}

fn run_verify_provenance(cli: &Cli, args: &ProvenanceArgs) -> Result<i32, (i32, String)> {
    let input_failure = |e| (version::failure_status(), e);
    let input = resolve(&args.input).map_err(input_failure)?;
    let policy = resolve(&args.policy).map_err(input_failure)?;
    let report = provenance::verify(
        &args.root,
        &input,
        &policy,
        args.source_cache_dir.as_deref(),
    )
    .map_err(input_failure)?;
    match cli.output {
        Output::Json => print_json(
            &serde_json::to_value(report).map_err(|e| (version::other_status(), e.to_string()))?,
        ),
        Output::Text => write_out(&report.summary(" ")),
        Output::Table => write_out(&format!("Check\tTarget\tStatus\n{}", report.summary("\t"))),
    }?;
    Ok(0)
}

fn run_check_tree(cli: &Cli, args: &RootArgs) -> Result<i32, (i32, String)> {
    if args.evaluated && !matches!(cli.output, Output::Json) {
        return Err((
            version::usage_status(),
            "--evaluated requires JSON output".into(),
        ));
    }
    let report = registry::check_tree(&args.root);
    let status = if report.errors.is_empty() {
        0
    } else {
        version::failure_status()
    };
    match cli.output {
        Output::Json => {
            let mut summary = json!({"Packages": report.packages, "Versions": report.versions, "Errors": report.errors});
            if args.evaluated && status == 0 {
                summary["Records"] = json!(report.evaluated);
            }
            print_json(&summary)
        }
        Output::Text => write_out(&format!(
            "Packages: {}\nVersions: {}\n",
            report.packages, report.versions
        ))
        .and_then(|()| {
            report
                .errors
                .iter()
                .try_for_each(|e| write_out(&format!("{e}\n")))
        }),
        Output::Table => write_out(&format!(
            "Packages\tVersions\n{}\t{}\n",
            report.packages, report.versions
        ))
        .and_then(|()| {
            report
                .errors
                .iter()
                .try_for_each(|e| write_out(&format!("{e}\n")))
        }),
    }?;
    Ok(status)
}

fn input_failure(error: String) -> (i32, String) {
    (version::failure_status(), error)
}

#[cfg(target_os = "linux")]
fn print_environment(
    result: environment_cli::Output,
    output: Output,
) -> Result<i32, (i32, String)> {
    match result {
        Ok((value, code)) => {
            if let Some(value) = value {
                match output {
                    Output::Json => print_json(&value)?,
                    Output::Text | Output::Table => {
                        let separator = if matches!(output, Output::Text) {
                            ": "
                        } else {
                            "\t"
                        };
                        if let Some(fields) = value.as_object() {
                            for (key, field) in fields {
                                write_out(&format!("{key}{separator}{field}\n"))?;
                            }
                        } else {
                            print_json(&value)?;
                        }
                    }
                }
            }
            Ok(code)
        }
        Err(error) => {
            eprintln!("{}", error.message);
            print_json(&error.json())?;
            Ok(error.exit)
        }
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "__home-login-watch")
    {
        unsafe { libc::umask(0o077) };
        let result = std::env::args()
            .nth(2)
            .ok_or_else(|| environment::Failure::invalid("profile is required"))
            .and_then(|profile| {
                environment::Host::local()
                    .and_then(|host| environment_login::watch(&host, &profile))
            });
        if let Err(err) = result {
            eprintln!("{}", err.message);
            std::process::exit(err.exit);
        }
        std::process::exit(0);
    }
    #[cfg(target_os = "linux")]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "__home-credentials")
    {
        unsafe { libc::umask(0o077) };
        let args: Vec<_> = std::env::args().skip(2).collect();
        let result = match args.as_slice() {
            [profile, generation, unit] => generation
                .parse::<u64>()
                .map_err(environment::Failure::invalid)
                .and_then(|n| {
                    environment::Host::local()
                        .and_then(|host| environment_credentials::worker(&host, profile, n, unit))
                }),
            _ => Err(environment::Failure::invalid(
                "invalid credential worker arguments",
            )),
        };
        if let Err(error) = result {
            eprintln!("credential preparation failed: {}", error.code);
            std::process::exit(error.exit);
        }
        std::process::exit(0);
    }
    #[cfg(target_os = "linux")]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "__home-worker")
    {
        unsafe { libc::umask(0o077) };
        let args: Vec<_> = std::env::args().skip(2).collect();
        let result = match args.as_slice() {
            [kind, id] if matches!(kind.as_str(), "apply" | "recover") => {
                environment::Host::local()
                    .and_then(|host| environment_operation::worker(&host, id, kind == "recover"))
            }
            _ => Err(environment::Failure::invalid("invalid worker arguments")),
        };
        match result {
            Ok(code) => std::process::exit(code),
            Err(error) => {
                eprintln!("{}", error.message);
                std::process::exit(error.exit);
            }
        }
    }
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "__evaluate-starlark")
    {
        match evaluate::worker() {
            Ok(()) => std::process::exit(0),
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(version::failure_status());
            }
        }
    }
    let cli =
        Cli::try_parse_from(normalize_args(std::env::args_os().collect())).unwrap_or_else(|e| {
            let success = matches!(
                e.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            );
            let _ = e.print();
            std::process::exit(if success { 0 } else { version::usage_status() });
        });
    match run(cli) {
        Ok(code) => std::process::exit(code),
        Err((code, error)) => {
            eprintln!("{error}");
            std::process::exit(code);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use clap::CommandFactory as _;

    use super::{Cli, VALUE_OPTIONS};

    fn collect_value_options(command: &clap::Command, out: &mut BTreeSet<String>) {
        for arg in command.get_arguments() {
            if let Some(long) = arg.get_long()
                && arg.get_action().takes_values()
            {
                out.insert(format!("--{long}"));
            }
        }
        for subcommand in command.get_subcommands() {
            if subcommand.get_name() == "help" {
                continue;
            }
            collect_value_options(subcommand, out);
        }
    }

    #[test]
    fn value_options_match_clap_command() {
        let mut actual = BTreeSet::new();
        collect_value_options(&Cli::command(), &mut actual);
        let listed: BTreeSet<String> = VALUE_OPTIONS.iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(listed, actual);
    }
}
