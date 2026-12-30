#![forbid(unsafe_code)]

mod formatting;
mod handoff_cli;

use std::env;
use std::process::ExitCode;

use pairtern::{
    RunId, RunState, SimulationScenario, StopAfter, format_pending, format_simulation_report,
    format_status, query_pending, query_status, run_simulation,
};

const HELP_TEXT: &str = "\
PairTern | Development handoff and offline simulation

Usage:
  pairtern --help
  pairtern status <RUN_ID>
  pairtern pending [--json | --summary]
  pairtern simulate <correct|flawed|failure> [--stop-after <delivery|claim|resolution>]
  pairtern handoff pack                  Preview selected Rust source ranges from stdin
  pairtern handoff bundle                Windows, send one verified package from stdin
  pairtern handoff changes <RUN_ID>      Validate edits using a claim receipt on stdin
  pairtern handoff doctor                Windows, check live prerequisites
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

Read-only commands (never create or modify files or directories):
  --help, -h         Show this help message
  status <RUN_ID>    Inspect derived protocol state for a single run
  pending [--json]   List incomplete or inconsistent runs sorted by ID
  pending --summary  Count runs by state without exposing identifiers

Offline simulation command (writes local .pairtern/ under cwd):
  simulate <SCENARIO> [--stop-after <STAGE>]
                     Run an offline simulated delivery and rule-based review loop
                     Scenarios: correct, flawed, failure
                     Optional --stop-after stages: delivery, claim, resolution

Handoff operations (single JSON output; pack is offline, others require CODEX_THREAD_ID):
  handoff doctor     Check the live profile, account and subscription without sending a task
  handoff develop    Send one UTF-8 prompt (up to 32 KiB on stdin) and queue a notification
                     Review the untrusted proposal separately before applying changes
  handoff worktree   Run one bounded Gemini turn in an existing linked Git worktree
                     Read strict JSON {worktree,prompt,allowed,timeout_secs} on stdin;
                     verify scope/hashes/content checks and queue a summary notification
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
  Read-only queries inspect local .pairtern/runs/<run_id>/ under the current
  working directory. `simulate` writes .pairtern/runs/<run_id>/ and
  .pairtern/artifacts/<run_id>/result.json under the current working directory.
  `handoff` also uses local .pairtern/ under the current working directory.

Exit codes:
  0  Operation succeeded with healthy state (or expected --stop-after pause)
  1  Origin/run/host failure, inconsistent/corrupt state, verification/protocol failure, or I/O error
  2  Invalid CLI usage, invalid arguments, invalid run identifier, or invalid stdin (zero writes)
";

const SIMULATE_USAGE: &str =
    "Usage: pairtern simulate <correct|flawed|failure> [--stop-after <delivery|claim|resolution>]";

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
    match args_ref.as_slice() {
        ["--help"] | ["-h"] | ["help"] => {
            print!("{HELP_TEXT}");
            ExitCode::SUCCESS
        }
        ["status", raw_run_id] => handle_status(raw_run_id),
        ["status"] | ["status", ..] => {
            eprintln!("Error: `status` requires exactly one <RUN_ID> argument.");
            eprintln!("Usage: pairtern status <RUN_ID>");
            ExitCode::from(2)
        }
        ["pending"] => handle_pending(PendingFormat::Text),
        ["pending", "--json"] => handle_pending(PendingFormat::Json),
        ["pending", "--summary"] => handle_pending(PendingFormat::Summary),
        ["pending", ..] => {
            eprintln!("Error: `pending` accepts either --json or --summary, or no flags.");
            eprintln!("Usage: pairtern pending [--json | --summary]");
            ExitCode::from(2)
        }
        ["simulate", rest @ ..] => handle_simulate(rest),
        ["handoff", rest @ ..] => handoff_cli::handle_handoff(rest),
        ["verify", "format"] => formatting::handle_verify_format(),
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

fn handle_status(raw_run_id: &str) -> ExitCode {
    let run_id = match RunId::new(raw_run_id) {
        Ok(id) => id,
        Err(err) => {
            eprintln!("Error: {err}");
            return ExitCode::from(2);
        }
    };

    let cwd = match env::current_dir() {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("Error: failed to determine current working directory: {err}");
            return ExitCode::from(1);
        }
    };

    match query_status(&cwd, &run_id) {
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

fn handle_pending(format: PendingFormat) -> ExitCode {
    let as_json = !matches!(format, PendingFormat::Text);
    let cwd = match env::current_dir() {
        Ok(cwd) => cwd,
        Err(err) => {
            if as_json {
                println!("{}", serde_json::json!({ "error": "cwd_unavailable" }));
            } else {
                eprintln!("Error: failed to determine current working directory: {err}");
            }
            return ExitCode::from(1);
        }
    };
    let report = match query_pending(&cwd) {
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

fn handle_simulate(args: &[&str]) -> ExitCode {
    let (scenario, stop_after) = match parse_simulate_args(args) {
        Ok(parsed) => parsed,
        Err(err) => {
            eprintln!("Error: {err}");
            eprintln!("{SIMULATE_USAGE}");
            return ExitCode::from(2);
        }
    };

    let cwd = match env::current_dir() {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("Error: failed to determine current working directory: {err}");
            return ExitCode::from(1);
        }
    };

    match run_simulation(&cwd, scenario, stop_after) {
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
