use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use pairtern::monitor::{
    DEFAULT_MONITOR_SNAPSHOT_LIMIT, MAX_MONITOR_SNAPSHOT_LIMIT, format_monitor_cli_frame,
    query_monitor_snapshot,
};

const REFRESH_INTERVAL: Duration = Duration::from_secs(2);

fn resolve_validated_monitor_root(explicit: Option<&Path>) -> Result<PathBuf, &'static str> {
    let candidate = match explicit {
        Some(path) => path.to_path_buf(),
        None => {
            let cwd = std::env::current_dir().map_err(|_| "cwd_unavailable")?;
            let raw = cwd.to_str().ok_or("invalid_store_root")?;
            crate::validate_store_root_syntax(raw).map_err(|_| "invalid_store_root")?;
            cwd
        }
    };
    crate::validate_existing_store_root_path(&candidate, false)?;
    Ok(candidate)
}

fn parse_snapshot_limit(args: &[&str]) -> Result<usize, ()> {
    match args {
        [] => Ok(DEFAULT_MONITOR_SNAPSHOT_LIMIT),
        ["--limit", raw] => {
            let parsed = raw.parse::<usize>().map_err(|_| ())?;
            if (1..=MAX_MONITOR_SNAPSHOT_LIMIT).contains(&parsed) {
                Ok(parsed)
            } else {
                Err(())
            }
        }
        _ => Err(()),
    }
}

pub(crate) fn handle_monitor_snapshot(args: &[&str], store_root: Option<&Path>) -> ExitCode {
    let limit = match parse_snapshot_limit(args) {
        Ok(n) => n,
        Err(()) => {
            println!(
                "{}",
                serde_json::json!({ "error": "usage_invalid_arguments" })
            );
            return ExitCode::from(2);
        }
    };

    let base = match resolve_validated_monitor_root(store_root) {
        Ok(dir) => dir,
        Err(code) => {
            println!("{}", serde_json::json!({ "error": code }));
            return ExitCode::from(1);
        }
    };

    let snapshot = match query_monitor_snapshot(&base, limit) {
        Ok(snap) => snap,
        Err(_) => {
            println!("{}", serde_json::json!({ "error": "monitor_unavailable" }));
            return ExitCode::from(1);
        }
    };

    match serde_json::to_string(&snapshot) {
        Ok(json) => println!("{json}"),
        Err(_) => {
            println!("{}", serde_json::json!({ "error": "serialization_error" }));
            return ExitCode::from(1);
        }
    }

    if snapshot.has_inconsistent {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

pub(crate) fn handle_monitor_cli(args: &[&str], store_root: Option<&Path>) -> ExitCode {
    if args != ["--cli"] {
        eprintln!("Error: `monitor` requires `--cli` with no extra arguments.");
        eprintln!("Usage: pairtern [--store-root <DIR>] monitor --cli");
        return ExitCode::from(2);
    }

    let base = match resolve_validated_monitor_root(store_root) {
        Ok(dir) => dir,
        Err(code) => {
            eprintln!("Error: failed to resolve store root ({code}).");
            return ExitCode::from(1);
        }
    };

    let mut stdout = io::stdout();
    let mut first = true;
    loop {
        let snapshot = match query_monitor_snapshot(&base, DEFAULT_MONITOR_SNAPSHOT_LIMIT) {
            Ok(snap) => snap,
            Err(_) => {
                eprintln!("Error: monitor_unavailable (failed to read monitor snapshot safely).");
                return ExitCode::from(1);
            }
        };

        let frame = format_monitor_cli_frame(&base, &snapshot);
        let write_res = if first {
            first = false;
            write!(stdout, "{frame}").and_then(|()| stdout.flush())
        } else {
            write!(stdout, "\x1b[2J\x1b[H{frame}").and_then(|()| stdout.flush())
        };
        if let Err(err) = write_res {
            if err.kind() == io::ErrorKind::BrokenPipe {
                return ExitCode::SUCCESS;
            }
            return ExitCode::from(1);
        }

        thread::sleep(REFRESH_INTERVAL);
    }
}
