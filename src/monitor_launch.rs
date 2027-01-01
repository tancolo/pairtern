//! Trusted Windows browser launcher for PairTern Local Web Monitor.
//!
//! Launch priority:
//! 1. Trusted Microsoft Edge installation in order:
//!    `ProgramFiles(x86)` -> `ProgramFiles` -> `LOCALAPPDATA`,
//!    subpath `Microsoft\Edge\Application\msedge.exe`.
//!    Every ancestor and the executable itself must be non-reparse/non-symlink.
//!    Launched directly (no shell) with separate `--app=<loopback_url>` argument.
//! 2. Trusted system default browser fallback (`%SYSTEMROOT%\System32\rundll32.exe`
//!    with `url.dll,FileProtocolHandler` and strictly validated self-generated loopback URL).
//! 3. Manual fallback printing the local URL and `pairtern monitor --cli` command.
//!
//! Never called from background dispatches; only invoked on explicit user `pairtern monitor`.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::monitor_stores::validate_store_root_syntax;
use crate::workflow::is_reparse_or_symlink;

pub const EDGE_ENV_PRIORITY: [&str; 3] = ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchCommand {
    pub executable: PathBuf,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchOutcome {
    EdgeApp {
        executable: PathBuf,
    },
    DefaultBrowserFallback {
        edge_reason: &'static str,
        executable: PathBuf,
    },
    ManualFallback {
        edge_reason: &'static str,
        fallback_reason: &'static str,
        message: String,
    },
}

/// Validates that `url` is strictly a self-generated IPv4 loopback HTTP URL of the form
/// `http://127.0.0.1:<port>/` with `1 <= port <= 65535`.
pub fn validate_loopback_monitor_url(url: &str) -> Result<(), &'static str> {
    let rest = url
        .strip_prefix("http://127.0.0.1:")
        .ok_or("invalid_loopback_url")?;
    let port_str = rest.strip_suffix('/').ok_or("invalid_loopback_url")?;
    if port_str.is_empty()
        || port_str.len() > 5
        || port_str.starts_with('0')
        || !port_str.bytes().all(|b| b.is_ascii_digit())
    {
        return Err("invalid_loopback_url");
    }
    let port: u16 = port_str.parse().map_err(|_| "invalid_loopback_url")?;
    if port == 0 {
        return Err("invalid_loopback_url");
    }
    Ok(())
}

/// Verifies that `path` is a clean absolute path to an existing regular non-reparse file
/// with no symlink/junction/reparse ancestors.
pub fn is_trusted_regular_executable(path: &Path) -> bool {
    let Some(raw) = path.to_str() else {
        return false;
    };
    if validate_store_root_syntax(raw).is_err() {
        return false;
    }

    for anc in path.ancestors().skip(1) {
        if anc.as_os_str().is_empty() || anc.parent().is_none() {
            break;
        }
        match fs::symlink_metadata(anc) {
            Ok(meta) => {
                if is_reparse_or_symlink(&meta) || !meta.is_dir() {
                    return false;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {}
            Err(_) => return false,
        }
    }

    match fs::symlink_metadata(path) {
        Ok(meta) => !is_reparse_or_symlink(&meta) && meta.is_file(),
        Err(_) => false,
    }
}

/// Discovers the first trusted `msedge.exe` across `ProgramFiles(x86)`, `ProgramFiles`,
/// and `LOCALAPPDATA` in strict order, rejecting any symlink/junction/reparse point.
pub fn discover_trusted_edge_with_env<F>(mut env_lookup: F) -> Result<PathBuf, &'static str>
where
    F: FnMut(&str) -> Option<OsString>,
{
    let mut saw_unsafe = false;
    for key in EDGE_ENV_PRIORITY {
        let Some(raw_dir) = env_lookup(key) else {
            continue;
        };
        let Ok(dir_str) = raw_dir.into_string() else {
            saw_unsafe = true;
            continue;
        };
        if validate_store_root_syntax(&dir_str).is_err() {
            saw_unsafe = true;
            continue;
        }
        let candidate = PathBuf::from(&dir_str)
            .join("Microsoft")
            .join("Edge")
            .join("Application")
            .join("msedge.exe");
        if is_trusted_regular_executable(&candidate) {
            return Ok(candidate);
        }
        if candidate.symlink_metadata().is_ok() {
            saw_unsafe = true;
        }
    }
    if saw_unsafe {
        Err("edge_untrusted_path")
    } else {
        Err("edge_not_found")
    }
}

/// Resolves the trusted Windows system default-browser launcher (`%SYSTEMROOT%\System32\rundll32.exe`).
pub fn discover_trusted_default_browser_launcher_with_env<F>(
    mut env_lookup: F,
) -> Result<PathBuf, &'static str>
where
    F: FnMut(&str) -> Option<OsString>,
{
    let raw = env_lookup("SYSTEMROOT")
        .or_else(|| env_lookup("WINDIR"))
        .ok_or("systemroot_missing")?;
    let dir_str = raw.into_string().map_err(|_| "systemroot_invalid")?;
    validate_store_root_syntax(&dir_str).map_err(|_| "systemroot_invalid")?;
    let candidate = PathBuf::from(&dir_str)
        .join("System32")
        .join("rundll32.exe");
    if is_trusted_regular_executable(&candidate) {
        Ok(candidate)
    } else {
        Err("default_browser_launcher_unavailable")
    }
}

/// Formats the user-facing fallback message with the exact local URL and CLI fallback command.
pub fn format_manual_fallback_message(url: &str, explicit_store_root: Option<&Path>) -> String {
    let cli_cmd = match explicit_store_root {
        Some(root) => format!("pairtern --store-root \"{}\" monitor --cli", root.display()),
        None => "pairtern monitor --cli".to_string(),
    };
    format!(
        "无法自动拉起 Edge 或系统默认浏览器。\n请手动在浏览器打开本地只读看板：{url}\n或改用终端只读视图：{cli_cmd}"
    )
}

/// Launches the local monitor UI using an injectable environment lookup and process spawner
/// so offline tests can verify every priority, reparse rejection, and fallback branch without
/// spawning a real browser.
pub fn launch_monitor_browser_with_deps<E, S>(
    url: &str,
    explicit_store_root: Option<&Path>,
    mut env_lookup: E,
    mut spawner: S,
) -> LaunchOutcome
where
    E: FnMut(&str) -> Option<OsString>,
    S: FnMut(&LaunchCommand) -> Result<(), &'static str>,
{
    if validate_loopback_monitor_url(url).is_err() {
        return LaunchOutcome::ManualFallback {
            edge_reason: "invalid_loopback_url",
            fallback_reason: "invalid_loopback_url",
            message: format_manual_fallback_message(url, explicit_store_root),
        };
    }

    let edge_reason = match discover_trusted_edge_with_env(&mut env_lookup) {
        Ok(edge_exe) => {
            let cmd = LaunchCommand {
                executable: edge_exe.clone(),
                args: vec![format!("--app={url}")],
            };
            match spawner(&cmd) {
                Ok(()) => {
                    return LaunchOutcome::EdgeApp {
                        executable: edge_exe,
                    };
                }
                Err(err) => err,
            }
        }
        Err(reason) => reason,
    };

    let fallback_reason = match discover_trusted_default_browser_launcher_with_env(&mut env_lookup)
    {
        Ok(launcher_exe) => {
            let cmd = LaunchCommand {
                executable: launcher_exe.clone(),
                args: vec!["url.dll,FileProtocolHandler".to_string(), url.to_string()],
            };
            match spawner(&cmd) {
                Ok(()) => {
                    return LaunchOutcome::DefaultBrowserFallback {
                        edge_reason,
                        executable: launcher_exe,
                    };
                }
                Err(err) => err,
            }
        }
        Err(reason) => reason,
    };

    LaunchOutcome::ManualFallback {
        edge_reason,
        fallback_reason,
        message: format_manual_fallback_message(url, explicit_store_root),
    }
}

/// Production Windows launcher for explicit user `pairtern monitor` invocation.
pub fn launch_monitor_browser(url: &str, explicit_store_root: Option<&Path>) -> LaunchOutcome {
    launch_monitor_browser_with_deps(
        url,
        explicit_store_root,
        |key| env::var_os(key),
        spawn_detached_process,
    )
}

fn spawn_detached_process(cmd: &LaunchCommand) -> Result<(), &'static str> {
    let mut proc_cmd = Command::new(&cmd.executable);
    proc_cmd
        .args(&cmd.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    proc_cmd.spawn().map(|_| ()).map_err(|_| "spawn_failed")
}
