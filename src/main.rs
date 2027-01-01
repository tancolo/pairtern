#![forbid(unsafe_code)]

mod formatting;
mod handoff_cli;
mod monitor_cli;

use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

use pairtern::{
    RunId, RunState, SimulationScenario, StopAfter, format_pending, format_simulation_report,
    format_status, query_pending, query_status, run_simulation,
};

const HELP_TEXT: &str = "\
PairTern | Development handoff and offline simulation

Usage:
  pairtern --help
  pairtern setup [--agy <ABSOLUTE_EXE>] [--codex <ABSOLUTE_EXE>]  Interactive Windows setup
  pairtern status <RUN_ID>
  pairtern pending [--json | --summary]
  pairtern monitor-snapshot [--limit <N>]
  pairtern monitor [--no-open | --cli]
  pairtern simulate <correct|flawed|failure> [--stop-after <delivery|claim|resolution>]
  pairtern --store-root <DIR> <status|pending|monitor-snapshot|monitor|simulate|handoff> ...
  pairtern handoff pack                  Preview selected Rust source ranges from stdin
  pairtern handoff bundle                Windows, send one verified package from stdin
  pairtern handoff changes <RUN_ID>      Validate edits using a claim receipt on stdin
  pairtern handoff doctor [--print-profile]
  pairtern handoff develop               Windows, one Gemini proposal from stdin
  pairtern handoff worktree              Windows, one bounded worktree run from stdin
  pairtern handoff start <correct|flawed|failure>
  pairtern handoff inspect <RUN_ID>
  pairtern handoff claim <RUN_ID>
  pairtern handoff evidence <RUN_ID>
  pairtern handoff finish <RUN_ID>
  pairtern verify format                 Offline Rust format check/candidate via stdin JSON

Launcher:
  Place pairtern.exe and ptern.cmd in the same directory on PATH to invoke
  either `pairtern` or `ptern` (for example, `ptern handoff inspect <RUN_ID>`).

Store root option:
  --store-root <DIR> Optional explicit absolute private directory for .pairtern/
                     Accepted before or after the subcommand. Defaults to cwd
                     when omitted. Rejects relative paths, UNC paths, traversal,
                     symlinks, junctions, and reparse points.

Read-only commands (never create or modify files or directories):
  --help, -h         Show this help message
  status <RUN_ID>    Inspect derived protocol state for a single run
  pending [--json]   List incomplete or inconsistent runs sorted by ID
  pending --summary  Count runs by state without exposing identifiers
  monitor-snapshot [--limit <N>]
                     Output unified vendor-neutral JSON snapshot without CODEX_THREAD_ID
  monitor [--no-open]
                     Read-only local loopback Web dashboard (Edge --app or URL with --no-open)
  monitor --cli      Read-only terminal view refreshing every 2 seconds (Ctrl+C to exit)

Offline simulation command (writes local .pairtern/ under store root):
  simulate <SCENARIO> [--stop-after <STAGE>]
                     Run an offline simulated delivery and rule-based review loop
                     Scenarios: correct, flawed, failure
                     Optional --stop-after stages: delivery, claim, resolution

Windows setup requires a terminal. Verify the installation before typing SAVE.
Setup and offline simulation are available. Live dispatch is blocked because
provider approval, spending and event semantics have not been verified.

Handoff operations (single JSON output, original CODEX_THREAD_ID required except
for offline pack, doctor --print-profile and local doctor checks):
  handoff doctor     Check local pins and context even without a Codex thread.
                     Full preflight requires the original thread and a pinned
                     Google Antigravity CLI (agy). No login, quota or model queries.
  handoff doctor --print-profile
                     Print candidate paths and executable hashes/version without
                     auto-trusting, saving live.json, or executing unknown programs
  handoff develop    Send one UTF-8 prompt (up to 32 KiB on stdin) and queue a notification
                     Review the untrusted proposal separately before applying changes
  handoff worktree   Run one bounded Gemini turn in a clean exclusive linked Git worktree
                     Read strict JSON {worktree,prompt,allowed,timeout_secs} plus optional
                     explicit observation strings {task_code,task_title} on stdin (never
                     inferred from prompt/path/run_id; historical tasks unchanged);
                     verify read-only Git identity/status, scope, hashes, UTF-8/no-NUL
                     content, and stability; record v2 bounded native facts or failure
                     details behind claim/evidence and queue a fixed identifier notice
  handoff start <SCENARIO>
                     Start a handoff run via the Windows native boundary
                     (simulation only, host sending disabled for start)
  handoff inspect <RUN_ID>
                     Read-only verification of handoff notification and run state
  handoff claim <RUN_ID>
                     Exclusively claim a delivered run and emit claim_receipt once
  handoff evidence <RUN_ID>
                     Read ClaimReceipt JSON from stdin (max 64 KiB) and return
                     original task criteria plus untrusted delivery evidence
  handoff finish <RUN_ID>
                     Read {claim_receipt,decision,reason,evidence} JSON from stdin
                     (max 64 KiB), record resolution, verify, and record ACK

Verification commands (offline, single JSON output, zero source writes):
  verify format      Format one Rust UTF-8 source from stdin JSON (max 64 KiB)
                     using pinned PAIRTERN_RUSTFMT without modifying files

Store:
  By default, commands use .pairtern/ under the current working directory.
  Pass --store-root <DIR> to bind .pairtern/ to an explicit stable private root.

Exit codes:
  0  Operation succeeded with healthy state (or expected --stop-after pause)
  1  Origin/run/host failure, inconsistent/corrupt state, verification/protocol failure, or I/O error
  2  Invalid CLI usage, invalid arguments, invalid store root, invalid run ID, or invalid stdin (zero writes)
";

const SIMULATE_USAGE: &str = "Usage: pairtern [--store-root <DIR>] simulate <correct|flawed|failure> [--stop-after <delivery|claim|resolution>]";

const MAX_STORE_ROOT_LEN: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StoreRootArgError {
    MissingValue,
    Duplicate,
    InvalidSyntax,
}

fn validate_store_root_syntax(raw: &str) -> Result<PathBuf, StoreRootArgError> {
    if raw.is_empty()
        || raw.len() > MAX_STORE_ROOT_LEN
        || raw != raw.trim()
        || raw.bytes().any(|b| b < 0x20 || b == 0x7F)
        || raw
            .chars()
            .any(|c| matches!(c, '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return Err(StoreRootArgError::InvalidSyntax);
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;
        if raw.starts_with(r"\\") || raw.as_bytes().iter().skip(2).any(|&b| b == b':') {
            return Err(StoreRootArgError::InvalidSyntax);
        }
        for seg in raw.split(['\\', '/']).skip(1) {
            if seg == "." || seg == ".." {
                return Err(StoreRootArgError::InvalidSyntax);
            }
        }
        let path = Path::new(raw);
        let mut comps = path.components();
        match comps.next() {
            Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_)) => {}
            _ => return Err(StoreRootArgError::InvalidSyntax),
        }
        if !matches!(comps.next(), Some(Component::RootDir)) {
            return Err(StoreRootArgError::InvalidSyntax);
        }
        let mut saw_normal = false;
        for comp in comps {
            match comp {
                Component::Normal(seg) => {
                    let s = seg.to_str().ok_or(StoreRootArgError::InvalidSyntax)?;
                    if s.is_empty() || s.ends_with('.') || s.ends_with(' ') {
                        return Err(StoreRootArgError::InvalidSyntax);
                    }
                    saw_normal = true;
                }
                _ => return Err(StoreRootArgError::InvalidSyntax),
            }
        }
        if !saw_normal {
            return Err(StoreRootArgError::InvalidSyntax);
        }
        Ok(path.to_path_buf())
    }
    #[cfg(not(windows))]
    {
        let path = Path::new(raw);
        if !path.is_absolute()
            || path
                .components()
                .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
        {
            return Err(StoreRootArgError::InvalidSyntax);
        }
        Ok(path.to_path_buf())
    }
}

fn extract_store_root<'a>(
    args: &[&'a str],
) -> Result<(Option<PathBuf>, Vec<&'a str>), StoreRootArgError> {
    let mut store_root: Option<PathBuf> = None;
    let mut remaining: Vec<&'a str> = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--store-root" {
            if store_root.is_some() {
                return Err(StoreRootArgError::Duplicate);
            }
            let Some(&val) = args.get(i + 1) else {
                return Err(StoreRootArgError::MissingValue);
            };
            store_root = Some(validate_store_root_syntax(val)?);
            i += 2;
        } else if args[i].starts_with("--store-root=") {
            return Err(StoreRootArgError::InvalidSyntax);
        } else {
            remaining.push(args[i]);
            i += 1;
        }
    }
    Ok((store_root, remaining))
}

#[cfg(windows)]
fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    meta.file_type().is_symlink() || (meta.file_attributes() & 0x400 != 0)
}

#[cfg(not(windows))]
fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

fn validate_existing_store_root_path(
    path: &Path,
    require_exists: bool,
) -> Result<(), &'static str> {
    for anc in path.ancestors() {
        match fs::symlink_metadata(anc) {
            Ok(meta) => {
                if is_reparse_or_symlink(&meta) {
                    return Err("invalid_store_root");
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("invalid_store_root"),
        }
    }
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_reparse_or_symlink(&meta) || !meta.is_dir() {
                return Err("invalid_store_root");
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound && !require_exists => Ok(()),
        Err(_) => Err("invalid_store_root"),
    }
}

fn resolve_store_root(
    explicit: Option<&Path>,
    require_exists: bool,
) -> Result<PathBuf, &'static str> {
    match explicit {
        Some(path) => {
            validate_existing_store_root_path(path, require_exists)?;
            Ok(path.to_path_buf())
        }
        None => env::current_dir().map_err(|_| "cwd_unavailable"),
    }
}

fn main() -> ExitCode {
    run_cli()
}

fn run_cli() -> ExitCode {
    let mut args = env::args_os();
    let _program = args.next();

    let raw_args: Vec<std::ffi::OsString> = args.collect();
    let mut str_args = Vec::with_capacity(raw_args.len());
    for arg in raw_args {
        match arg.into_string() {
            Ok(s) => str_args.push(s),
            Err(_) => {
                eprintln!("Error: command-line arguments must be valid UTF-8.");
                eprintln!("Run `pairtern --help` for usage.");
                return ExitCode::from(2);
            }
        }
    }

    let args_ref: Vec<&str> = str_args.iter().map(String::as_str).collect();
    if let ["setup", args @ ..] = args_ref.as_slice() {
        #[cfg(windows)]
        return match pairtern::native::setup_interactive(args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(code) => {
                eprintln!("Setup stopped ({code}). No profile change.");
                ExitCode::from(if code == "usage_invalid_arguments" {
                    2
                } else {
                    1
                })
            }
        };
        #[cfg(not(windows))]
        {
            let _ = args;
            eprintln!("setup requires Windows.");
            return ExitCode::from(1);
        }
    }
    let is_handoff = args_ref.contains(&"handoff");
    let (store_root, filtered) = match extract_store_root(&args_ref) {
        Ok(parsed) => parsed,
        Err(err) => {
            if is_handoff {
                let code = match err {
                    StoreRootArgError::InvalidSyntax => "invalid_store_root",
                    StoreRootArgError::MissingValue | StoreRootArgError::Duplicate => {
                        "usage_invalid_arguments"
                    }
                };
                println!("{}", handoff_cli::error_json("handoff", code));
                return ExitCode::from(2);
            }
            match err {
                StoreRootArgError::MissingValue => {
                    eprintln!("Error: `--store-root` requires an absolute directory path.");
                }
                StoreRootArgError::Duplicate => {
                    eprintln!("Error: duplicate `--store-root` option is not allowed.");
                }
                StoreRootArgError::InvalidSyntax => {
                    eprintln!(
                        "Error: invalid `--store-root` path (expected a clean absolute local directory path)."
                    );
                }
            }
            return ExitCode::from(2);
        }
    };

    match filtered.as_slice() {
        ["--help"] | ["-h"] | ["help"] => {
            if store_root.is_some() {
                eprintln!("Error: `--store-root` is not accepted with `--help`.");
                return ExitCode::from(2);
            }
            print!("{HELP_TEXT}");
            ExitCode::SUCCESS
        }
        ["status", raw_run_id] => handle_status(raw_run_id, store_root.as_deref()),
        ["status"] | ["status", ..] => {
            eprintln!("Error: `status` requires exactly one <RUN_ID> argument.");
            eprintln!("Usage: pairtern [--store-root <DIR>] status <RUN_ID>");
            ExitCode::from(2)
        }
        ["pending"] => handle_pending(PendingFormat::Text, store_root.as_deref()),
        ["pending", "--json"] => handle_pending(PendingFormat::Json, store_root.as_deref()),
        ["pending", "--summary"] => handle_pending(PendingFormat::Summary, store_root.as_deref()),
        ["pending", ..] => {
            eprintln!("Error: `pending` accepts either --json or --summary, or no flags.");
            eprintln!("Usage: pairtern [--store-root <DIR>] pending [--json | --summary]");
            ExitCode::from(2)
        }
        ["monitor-snapshot", rest @ ..] => {
            monitor_cli::handle_monitor_snapshot(rest, store_root.as_deref())
        }
        ["monitor", rest @ ..] => handle_monitor_dispatch(rest, store_root.as_deref()),
        ["simulate", rest @ ..] => handle_simulate(rest, store_root.as_deref()),
        ["handoff", rest @ ..] => handoff_cli::handle_handoff(rest, store_root.as_deref()),
        ["verify", "format"] => {
            if store_root.is_some() {
                eprintln!("Error: `--store-root` is not supported for `verify format`.");
                return ExitCode::from(2);
            }
            formatting::handle_verify_format()
        }
        ["verify"] | ["verify", ..] => {
            eprintln!("Error: `verify` requires exactly `format` with no extra arguments.");
            eprintln!("Usage: pairtern verify format");
            ExitCode::from(2)
        }
        [] => {
            eprintln!("Error: missing command. Run `pairtern --help` for usage.");
            ExitCode::from(2)
        }
        [unknown, ..] => {
            eprintln!("Error: unknown or unsupported command '{unknown}'.");
            eprintln!("Run `pairtern --help` for usage.");
            ExitCode::from(2)
        }
    }
}

fn handle_monitor_dispatch(args: &[&str], store_root: Option<&Path>) -> ExitCode {
    match pairtern::monitor_web::parse_monitor_args(args) {
        Ok(pairtern::monitor_web::MonitorCliMode::Cli) => {
            monitor_cli::handle_monitor_cli(args, store_root)
        }
        Ok(pairtern::monitor_web::MonitorCliMode::Web { .. }) => {
            let cwd = match env::current_dir() {
                Ok(dir) => dir,
                Err(_) => {
                    eprintln!("Error: failed to resolve store root (cwd_unavailable).");
                    return ExitCode::from(1);
                }
            };
            if let Some(root) = store_root {
                if validate_existing_store_root_path(root, false).is_err() {
                    eprintln!("Error: failed to resolve store root (invalid_store_root).");
                    return ExitCode::from(1);
                }
            } else {
                let cwd_ok = cwd
                    .to_str()
                    .ok_or("invalid_store_root")
                    .and_then(|s| validate_store_root_syntax(s).map_err(|_| "invalid_store_root"))
                    .and_then(|_| validate_existing_store_root_path(&cwd, true));
                if let Err(code) = cwd_ok {
                    eprintln!("Error: failed to resolve store root ({code}).");
                    return ExitCode::from(1);
                }
            }
            match pairtern::monitor_web::run_monitor_web_cli(args, store_root, &cwd) {
                Ok(()) => ExitCode::SUCCESS,
                Err(code) => {
                    eprintln!("Error: failed to start monitor web ({code}).");
                    ExitCode::from(1)
                }
            }
        }
        Err(_) => {
            eprintln!("Error: `monitor` accepts no flags, `--no-open`, or `--cli`.");
            eprintln!("Usage: pairtern [--store-root <DIR>] monitor [--no-open | --cli]");
            ExitCode::from(2)
        }
    }
}

fn handle_status(raw_run_id: &str, store_root: Option<&Path>) -> ExitCode {
    let run_id = match RunId::new(raw_run_id) {
        Ok(id) => id,
        Err(err) => {
            eprintln!("Error: {err}");
            return ExitCode::from(2);
        }
    };

    let base = match resolve_store_root(store_root, false) {
        Ok(dir) => dir,
        Err(code) => {
            eprintln!("Error: failed to resolve store root ({code}).");
            return ExitCode::from(1);
        }
    };

    match query_status(&base, &run_id) {
        Ok(status) => {
            print!("{}", format_status(&status));
            if status.state == RunState::Inconsistent {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(err) => {
            eprintln!("Error: {err}");
            ExitCode::from(1)
        }
    }
}

enum PendingFormat {
    Text,
    Json,
    Summary,
}

fn handle_pending(format: PendingFormat, store_root: Option<&Path>) -> ExitCode {
    let as_json = !matches!(format, PendingFormat::Text);
    let base = match resolve_store_root(store_root, false) {
        Ok(dir) => dir,
        Err(code) => {
            if as_json {
                println!("{}", serde_json::json!({ "error": code }));
            } else {
                eprintln!("Error: failed to resolve store root ({code}).");
            }
            return ExitCode::from(1);
        }
    };
    let report = match query_pending(&base) {
        Ok(report) => report,
        Err(err) => {
            if as_json {
                println!("{}", serde_json::json!({ "error": "pending_unavailable" }));
            } else {
                eprintln!("Error: {err}");
            }
            return ExitCode::from(1);
        }
    };
    match format {
        PendingFormat::Text => print!("{}", format_pending(&report)),
        PendingFormat::Json => println!("{}", pending_json(&report)),
        PendingFormat::Summary => println!(
            "{}",
            serde_json::json!({
                "total":report.entries.len(),
                "by_state":report.state_counts(),
                "has_inconsistent":report.has_inconsistent,
            })
        ),
    }
    if report.has_inconsistent {
        ExitCode::from(1)
    } else {
        ExitCode::from(0)
    }
}

fn pending_json(report: &pairtern::PendingReport) -> serde_json::Value {
    let entries: Vec<serde_json::Value> = report
        .entries
        .iter()
        .map(|entry| {
            serde_json::json!({
                "run_id": entry.run_key.as_str(),
                "state": entry.state.as_str(),
                "verify_ack_only": entry.verify_ack_only,
                "issue_count": entry.issues.len(),
            })
        })
        .collect();
    serde_json::json!({
        "has_inconsistent": report.has_inconsistent,
        "entries": entries,
    })
}

fn handle_simulate(args: &[&str], store_root: Option<&Path>) -> ExitCode {
    let (scenario, stop_after) = match parse_simulate_args(args) {
        Ok(parsed) => parsed,
        Err(err) => {
            eprintln!("Error: {err}");
            eprintln!("{SIMULATE_USAGE}");
            return ExitCode::from(2);
        }
    };

    let base = match resolve_store_root(store_root, true) {
        Ok(dir) => dir,
        Err(code) => {
            eprintln!("Error: failed to resolve store root ({code}).");
            return ExitCode::from(1);
        }
    };

    match run_simulation(&base, scenario, stop_after) {
        Ok(report) => {
            print!("{}", format_simulation_report(&report));
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("Error: {err}");
            ExitCode::from(1)
        }
    }
}

fn parse_simulate_args(args: &[&str]) -> Result<(SimulationScenario, Option<StopAfter>), String> {
    let Some((&first, rest)) = args.split_first() else {
        return Err(
            "`simulate` requires a scenario argument: correct, flawed, or failure.".to_string(),
        );
    };

    let Some(scenario) = SimulationScenario::parse(first) else {
        return Err(format!(
            "invalid simulation scenario '{first}' (expected: correct, flawed, or failure)."
        ));
    };

    if rest.is_empty() {
        return Ok((scenario, None));
    }

    let stop_flag_count = rest.iter().filter(|&&arg| arg == "--stop-after").count();
    if stop_flag_count > 1 {
        return Err("duplicate `--stop-after` option is not allowed.".to_string());
    }

    match rest {
        ["--stop-after"] => Err(
            "`--stop-after` requires a stage value: delivery, claim, or resolution.".to_string(),
        ),
        ["--stop-after", raw_stage] => {
            let Some(stage) = StopAfter::parse(raw_stage) else {
                return Err(format!(
                    "invalid `--stop-after` stage '{raw_stage}' (expected: delivery, claim, or resolution)."
                ));
            };
            Ok((scenario, Some(stage)))
        }
        [unexpected, ..] => Err(format!(
            "unexpected or unsupported argument '{unexpected}' for `simulate`."
        )),
        [] => Ok((scenario, None)),
    }
}

#[cfg(test)]
mod store_root_tests {
    use super::*;

    #[test]
    fn extract_store_root_supports_optional_explicit_root_and_rejects_bad_forms() {
        let (root, rest) = extract_store_root(&["pending", "--json"]).unwrap();
        assert!(root.is_none());
        assert_eq!(rest, vec!["pending", "--json"]);

        let (root2, rest2) =
            extract_store_root(&["--store-root", r"D:\private-store", "pending", "--summary"])
                .unwrap();
        assert_eq!(root2, Some(PathBuf::from(r"D:\private-store")));
        assert_eq!(rest2, vec!["pending", "--summary"]);

        let (root3, rest3) =
            extract_store_root(&["handoff", "inspect", "run-1", "--store-root", r"D:\store"])
                .unwrap();
        assert_eq!(root3, Some(PathBuf::from(r"D:\store")));
        assert_eq!(rest3, vec!["handoff", "inspect", "run-1"]);

        assert_eq!(
            extract_store_root(&["--store-root"]),
            Err(StoreRootArgError::MissingValue)
        );
        assert_eq!(
            extract_store_root(&["--store-root", r"D:\a", "--store-root", r"D:\b", "pending"]),
            Err(StoreRootArgError::Duplicate)
        );
        for bad in [
            "",
            ".",
            r".\store",
            r"D:\a\..\b",
            r"\\server\share\store",
            r"C:\",
            r"D:\store:ads",
            "relative/store",
        ] {
            assert_eq!(
                extract_store_root(&["--store-root", bad, "pending"]),
                Err(StoreRootArgError::InvalidSyntax),
                "expected InvalidSyntax for {bad:?}"
            );
        }
    }
}
