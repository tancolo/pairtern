#![forbid(unsafe_code)]

use std::env;
use std::process::ExitCode;

use pairtern::{
    RunId, RunState, SimulationScenario, StopAfter, format_pending, format_simulation_report,
    format_status, query_pending, query_status, run_simulation,
};

const HELP_TEXT: &str = "\
PairTern Protocol & Offline Simulation CLI

Usage:
  pairtern --help
  pairtern status <RUN_ID>
  pairtern pending
  pairtern simulate <correct|flawed|failure> [--stop-after <delivery|claim|resolution>]

Launcher:
  Place pairtern.exe and ptern.cmd in the same directory on PATH to invoke
  either `pairtern` or `ptern`.

Read-only commands (never create or modify files or directories):
  --help, -h         Show this help message
  status <RUN_ID>    Inspect derived protocol state for a single run
  pending            List all incomplete or inconsistent runs sorted by ID

Offline simulation command (writes local .pairtern/ under cwd):
  simulate <SCENARIO> [--stop-after <STAGE>]
                     Run an offline simulated delivery and rule-based review loop
                     Scenarios: correct, flawed, failure
                     Optional --stop-after stages: delivery, claim, resolution

Store:
  Read-only queries inspect local .pairtern/runs/<run_id>/ under the current
  working directory. `simulate` writes .pairtern/runs/<run_id>/ and
  .pairtern/artifacts/<run_id>/result.json under the current working directory.

Exit codes:
  0  Command succeeded with healthy state (or expected --stop-after pause)
  1  Run not found, inconsistent/corrupt state, verification/protocol failure, or I/O error
  2  Invalid CLI usage, invalid arguments, or invalid run identifier (zero writes)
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
        ["pending"] => handle_pending(),
        ["pending", ..] => {
            eprintln!("Error: `pending` does not accept additional arguments.");
            eprintln!("Usage: pairtern pending");
            ExitCode::from(2)
        }
        ["simulate", rest @ ..] => handle_simulate(rest),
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

fn handle_pending() -> ExitCode {
    let cwd = match env::current_dir() {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("Error: failed to determine current working directory: {err}");
            return ExitCode::from(1);
        }
    };

    match query_pending(&cwd) {
        Ok(report) => {
            print!("{}", format_pending(&report));
            if report.has_inconsistent {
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
