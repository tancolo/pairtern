#![forbid(unsafe_code)]

use std::env;
use std::process::ExitCode;

use pairtern::{RunId, RunState, format_pending, format_status, query_pending, query_status};

const HELP_TEXT: &str = "\
PairTern W02 Read-Only Protocol CLI

Usage:
  pairtern --help
  pairtern status <RUN_ID>
  pairtern pending

Launcher:
  Place pairtern.exe and ptern.cmd in the same directory on PATH to invoke
  either `pairtern` or `ptern`.

Commands (read-only; never creates or modifies files or directories):
  --help, -h         Show this help message
  status <RUN_ID>    Inspect derived protocol state for a single run
  pending            List all incomplete or inconsistent runs sorted by ID

Store:
  Reads local .pairtern/runs/<run_id>/ under the current working directory.

Exit codes:
  0  Command succeeded with healthy state
  1  Run not found, inconsistent/corrupt state detected, or I/O error
  2  Invalid CLI usage or invalid run identifier
";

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
        [] => {
            eprintln!("Error: missing command. Run `pairtern --help` for usage.");
            ExitCode::from(2)
        }
        [unknown, ..] => {
            eprintln!(
                "Error: unknown or unsupported command '{unknown}'. PairTern W02 CLI is strictly read-only."
            );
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
