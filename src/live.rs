//! Windows-only, explicitly provisioned, one-turn local adapter.
use super::{NativeTransport, TrustedLaunchPolicy, trusted_path};
use crate::{
    HandoffStartReport,
    development::{Job, MAX_ANSWER, MAX_PROMPT, MonitorLaunchSpec, Proposal},
    execution::{
        ExecutionError, extract_validated_init_session, validate_captured_stream,
        validate_strict_proposal_stream,
    },
    monitor::{
        MonitorActor, MonitorEventKind, MonitorStepLifecycle, ParsedMonitorEvent,
        is_safe_relative_path,
    },
    monitor_storage::{MonitorLiveSink, MonitorSessionConfig, MonitorSessionHooks},
    notification::reject_duplicate_json_keys,
    observation::{is_file_mutating_tool, is_file_reading_tool, parse_known_exit_code},
    protocol::Timestamp,
    trusted::OriginBinding,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256, Sha512};
use std::{
    collections::BTreeSet,
    env,
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::{Component, Path, PathBuf, Prefix},
    process::{Command, Stdio},
    sync::mpsc::RecvTimeoutError,
    thread,
    time::{Duration, Instant},
};

type Check<T> = Result<T, &'static str>;
pub const MODEL: &str = "gemini-4-neon-high";
pub const DEFAULT_VERIFIED_AGY_VERSION: &str = "1.6.5";
pub const STDOUT_BYTE_LIMIT: u64 = 8_000_000;
pub const STDERR_BYTE_LIMIT: u64 = 256_000;
pub const LIVE_READ_CHUNK_BYTES: usize = 8192;
pub const LIVE_MAX_LINE_BYTES: usize = 64 * 1024;
const MIN_CAPTURE_TIMEOUT_SECS: u64 = 1;
const MAX_CAPTURE_TIMEOUT_SECS: u64 = 2700;
const MAX_PROFILE_BYTES: u64 = 8192;
const MAX_AGY_VERSION_BYTES: usize = 64;
const MAX_PROJECT_INSTRUCTION_BYTES: u64 = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextMode {
    Proposal,
    Worktree,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    agy: String,
    agy_sha512: String,
    #[serde(default)]
    agy_version: Option<String>,
    #[serde(default, rename = "account_sha256")]
    _legacy_account: Option<serde::de::IgnoredAny>,
    codex: String,
    codex_sha256: String,
    #[serde(default)]
    git: Option<String>,
    #[serde(default)]
    git_sha256: Option<String>,
}

impl Profile {
    fn expected_agy_version(&self) -> &str {
        self.agy_version
            .as_deref()
            .unwrap_or(DEFAULT_VERIFIED_AGY_VERSION)
    }

    fn git_pin(&self) -> Option<(&Path, &str)> {
        match (self.git.as_deref(), self.git_sha256.as_deref()) {
            (Some(path), Some(hash)) => Some((Path::new(path), hash)),
            _ => None,
        }
    }
}

fn is_valid_version_string(version: &str) -> bool {
    !version.is_empty()
        && version.len() <= MAX_AGY_VERSION_BYTES
        && version == version.trim()
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+'))
}

fn is_lower_hex(s: &str, expected_len: usize) -> bool {
    s.len() == expected_len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn parse_profile_bytes(bytes: &[u8]) -> Check<Profile> {
    require(
        !bytes.is_empty() && bytes.len() as u64 <= MAX_PROFILE_BYTES,
        "profile_invalid",
    )?;
    let text = std::str::from_utf8(bytes).map_err(|_| "profile_invalid")?;
    let trimmed = text.trim_start_matches([' ', '\t', '\r', '\n']);
    require(trimmed.starts_with('{'), "profile_invalid")?;
    reject_duplicate_json_keys(text).map_err(|_| "profile_invalid")?;
    let profile: Profile = serde_json::from_str(text).map_err(|_| "profile_invalid")?;
    if let Some(version) = profile.agy_version.as_deref() {
        require(is_valid_version_string(version), "profile_invalid")?;
    }
    match (profile.git.as_deref(), profile.git_sha256.as_deref()) {
        (None, None) => {}
        (Some(git_path), Some(git_hash)) => {
            require(
                !git_path.trim().is_empty() && is_lower_hex(git_hash, 64),
                "profile_invalid",
            )?;
        }
        _ => return Err("profile_invalid"),
    }
    Ok(profile)
}

/// Validates a `live.json` profile payload offline and returns the resolved expected AGY version
/// (either the explicit user-confirmed `agy_version` or `DEFAULT_VERIFIED_AGY_VERSION`).
pub fn validate_profile_json(bytes: &[u8]) -> Check<String> {
    let profile = parse_profile_bytes(bytes)?;
    Ok(profile.expected_agy_version().to_string())
}

fn require(ok: bool, code: &'static str) -> Check<()> {
    if ok { Ok(()) } else { Err(code) }
}

fn settings() -> String {
    let deny: Vec<_> = [
        "command",
        "read_file",
        "write_file",
        "read_url",
        "execute_url",
        "mcp",
        "download_url",
    ]
    .map(|s| format!("{s}(*)"))
    .into();
    json!({
        "useG1Credits": false,
        "modelProvider": "",
        "agentMode": "",
        "toolPermission": "strict",
        "allowNonWorkspaceAccess": false,
        "enableTerminalSandbox": true,
        "disableSlashCommands": true,
        "permissions": { "deny": deny }
    })
    .to_string()
}

fn worktree_settings() -> String {
    json!({
        "useG1Credits": false,
        "modelProvider": "",
        "allowNonWorkspaceAccess": false,
        "enableTerminalSandbox": true,
        "disableSlashCommands": true,
        "permissions": {
            "deny": [
                "read_url(*)",
                "execute_url(*)",
                "mcp(*)",
                "download_url(*)"
            ]
        }
    })
    .to_string()
}

pub fn proposal_settings_json() -> String {
    settings()
}

pub fn worktree_settings_json() -> String {
    worktree_settings()
}

pub fn preflight_cli_args() -> [&'static str; 1] {
    ["--version"]
}

pub fn proposal_invocation_args(settings_json: &str) -> [&str; 13] {
    [
        "--no-server",
        "--sandbox",
        "--disable-slash-commands",
        "--settings",
        settings_json,
        "--model",
        MODEL,
        "--print-timeout",
        "240s",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
    ]
}

pub fn worktree_invocation_args(settings_json: &str) -> [&str; 13] {
    [
        "--no-server",
        "--sandbox",
        "--disable-slash-commands",
        "--settings",
        settings_json,
        "--model",
        MODEL,
        "--print-timeout",
        "0",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
    ]
}

fn variable(key: &str) -> Check<String> {
    env::var(key).map_err(|_| "environment_missing")
}

fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink() || (meta.file_attributes() & 0x400 != 0)
}

fn validate_trusted_instruction_file(path: &Path) -> Check<()> {
    let meta = fs::symlink_metadata(path).map_err(|_| "workspace_context")?;
    require(
        !is_reparse_or_symlink(&meta)
            && meta.is_file()
            && meta.len() <= MAX_PROJECT_INSTRUCTION_BYTES,
        "workspace_context",
    )?;
    let mut bytes = Vec::new();
    let file = File::open(path).map_err(|_| "workspace_context")?;
    let handle_meta = file.metadata().map_err(|_| "workspace_context")?;
    require(
        !is_reparse_or_symlink(&handle_meta) && handle_meta.is_file(),
        "workspace_context",
    )?;
    file.take(MAX_PROJECT_INSTRUCTION_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "workspace_context")?;
    require(
        bytes.len() as u64 <= MAX_PROJECT_INSTRUCTION_BYTES
            && !bytes.contains(&0)
            && std::str::from_utf8(&bytes).is_ok(),
        "workspace_context",
    )?;
    Ok(())
}

/// Audits global `.gemini` configuration and workspace/ancestor context isolation.
///
/// - `ContextMode::Proposal` stays minimal and rejects all instruction/agent/hooks files in
///   `cwd` and its ancestors.
/// - `ContextMode::Worktree` permits regular non-reparse UTF-8 `AGENTS.md` and `GEMINI.md`
///   trusted project instruction files inside `cwd`, while rejecting hooks/settings/agent dirs
///   inside `cwd` (`workspace_hooks_or_settings`) and rejecting any instruction/agent/hooks/
///   settings files in ancestor directories above `cwd` (`ancestor_context_risk`).
pub fn check_context_for_mode(home: &Path, cwd: &Path, mode: ContextMode) -> Check<()> {
    let gemini = home.join(".gemini");
    for item in [
        "GEMINI.md",
        "AGENTS.md",
        "config/GEMINI.md",
        "config/AGENTS.md",
        "config/hooks.json",
        "antigravity-cli/hooks.json",
    ] {
        let path = gemini.join(item);
        require(
            !path.try_exists().map_err(|_| "context")?
                || fs::metadata(path).is_ok_and(|m| m.len() == 0),
            "global_context",
        )?;
    }
    let cfg = gemini.join("antigravity-cli/settings.json");
    if cfg.try_exists().map_err(|_| "settings")? {
        let raw = fs::read_to_string(cfg).map_err(|_| "settings")?;
        let v: Value =
            serde_json::from_str(raw.trim_start_matches('\u{feff}')).map_err(|_| "settings")?;
        require(
            v.as_object().is_some_and(|o| {
                o.keys().all(|s| {
                    matches!(
                        s.as_str(),
                        "colorScheme" | "trustedWorkspaces" | "useG1Credits" | "modelProvider"
                    )
                })
            }) && v.get("useG1Credits").is_none_or(|x| x == false)
                && v.get("modelProvider").is_none_or(|x| x == ""),
            "settings",
        )?;
    }

    match mode {
        ContextMode::Proposal => {
            for dir in cwd.ancestors() {
                for name in [
                    "GEMINI.md",
                    "AGENTS.md",
                    ".agent",
                    ".agents",
                    ".gemini",
                    "hooks.json",
                    "docker.exe",
                ] {
                    if dir.as_os_str().eq_ignore_ascii_case(home.as_os_str())
                        && matches!(name, ".gemini" | ".agents")
                    {
                        continue;
                    }
                    require(
                        !dir.join(name).try_exists().map_err(|_| "context")?,
                        "workspace_context",
                    )?;
                }
            }
        }
        ContextMode::Worktree => {
            // Inside the worktree root: allow trusted regular UTF-8 project instruction files,
            // but block hooks/settings/agent directories and shadowed docker.exe.
            for instr in ["AGENTS.md", "GEMINI.md"] {
                let path = cwd.join(instr);
                if path.try_exists().map_err(|_| "context")? {
                    validate_trusted_instruction_file(&path)?;
                }
            }
            for risk_name in [".gemini", ".agent", ".agents", "hooks.json"] {
                require(
                    !cwd.join(risk_name).try_exists().map_err(|_| "context")?,
                    "workspace_hooks_or_settings",
                )?;
            }
            require(
                !cwd.join("docker.exe").try_exists().map_err(|_| "context")?,
                "workspace_context",
            )?;

            // Any instruction, hooks, settings, agent dir, or docker.exe in a strict ancestor
            // directory above the worktree is rejected as ancestor context risk.
            for dir in cwd.ancestors().skip(1) {
                for name in [
                    "GEMINI.md",
                    "AGENTS.md",
                    ".agent",
                    ".agents",
                    ".gemini",
                    "hooks.json",
                    "docker.exe",
                ] {
                    if dir.as_os_str().eq_ignore_ascii_case(home.as_os_str())
                        && matches!(name, ".gemini" | ".agents")
                    {
                        continue;
                    }
                    require(
                        !dir.join(name).try_exists().map_err(|_| "context")?,
                        "ancestor_context_risk",
                    )?;
                }
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EnvProfile {
    Minimal,
    WorktreeDev,
}

const BASE_ENV_KEYS: &[&str] = &[
    "SYSTEMROOT",
    "WINDIR",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
    "USERNAME",
    "HOMEDRIVE",
    "HOMEPATH",
    "PROGRAMDATA",
    "COMSPEC",
    "PROCESSOR_ARCHITECTURE",
];

const WORKTREE_BUILD_ENV_KEYS: &[&str] = &[
    "PATHEXT",
    "LIB",
    "INCLUDE",
    "LIBPATH",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "SYSTEMDRIVE",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "COMMONPROGRAMFILES",
    "COMMONPROGRAMFILES(X86)",
    "NUMBER_OF_PROCESSORS",
    "OS",
];

fn normalize_drive_path_components(path: &Path) -> Option<Vec<String>> {
    let raw = path.to_str()?;
    if raw.is_empty()
        || raw != raw.trim()
        || raw.bytes().any(|b| b < 0x20 || b == 0x7F)
        || raw.contains('"')
    {
        return None;
    }
    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'\\'
        {
            rest
        } else {
            return None;
        }
    } else {
        raw
    };
    for seg in stripped.split(['\\', '/']).skip(1) {
        if seg == "." || seg == ".." {
            return None;
        }
    }
    let mut comps = Path::new(stripped).components();
    let mut out = Vec::new();
    match comps.next() {
        Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_)) => {
            out.push(prefix.as_os_str().to_str()?.to_ascii_lowercase());
        }
        _ => return None,
    }
    match comps.next() {
        Some(Component::RootDir) => out.push("/".to_string()),
        _ => return None,
    }
    for comp in comps {
        match comp {
            Component::Normal(seg) => out.push(seg.to_str()?.to_ascii_lowercase()),
            _ => return None,
        }
    }
    Some(out)
}

fn build_worktree_path(
    host_path: Option<&OsStr>,
    system_root: &str,
    worktree_cwd: &Path,
    process_cwd: Option<&Path>,
) -> OsString {
    let wt_norm = normalize_drive_path_components(worktree_cwd);
    let proc_norm = process_cwd.and_then(normalize_drive_path_components);
    let mut seen: BTreeSet<Vec<String>> = BTreeSet::new();
    let mut entries: Vec<PathBuf> = Vec::new();

    if let Some(raw_path) = host_path {
        for entry in env::split_paths(raw_path) {
            let Some(norm) = normalize_drive_path_components(&entry) else {
                continue;
            };
            if let Some(ref wt) = wt_norm
                && ((wt.len() > 2 && norm.starts_with(wt)) || norm == *wt)
            {
                continue;
            }
            if let Some(ref proc_dir) = proc_norm
                && norm == *proc_dir
            {
                continue;
            }
            if seen.insert(norm) {
                entries.push(entry);
            }
        }
    }

    let sys_trimmed = system_root.trim_end_matches(['\\', '/']);
    for required in [
        format!("{sys_trimmed}\\System32"),
        sys_trimmed.to_string(),
        format!("{sys_trimmed}\\System32\\WindowsPowerShell\\v1.0"),
    ] {
        let req_path = PathBuf::from(&required);
        match normalize_drive_path_components(&req_path) {
            Some(norm) => {
                if seen.insert(norm) {
                    entries.push(req_path);
                }
            }
            None => entries.push(req_path),
        }
    }

    env::join_paths(&entries).unwrap_or_else(|_| {
        OsString::from(format!(
            "{sys_trimmed}\\System32;{sys_trimmed};{sys_trimmed}\\System32\\WindowsPowerShell\\v1.0"
        ))
    })
}

fn build_client_env_from_lookup<F>(
    profile: EnvProfile,
    worktree_cwd: &Path,
    process_cwd: Option<&Path>,
    mut lookup: F,
) -> Check<Vec<(&'static str, OsString)>>
where
    F: FnMut(&str) -> Option<OsString>,
{
    let system = lookup("SYSTEMROOT")
        .and_then(|v| v.into_string().ok())
        .ok_or("environment_missing")?;
    let path_value = match profile {
        EnvProfile::Minimal => OsString::from(format!("{system}\\System32;{system}")),
        EnvProfile::WorktreeDev => {
            let host_path = lookup("PATH");
            build_worktree_path(host_path.as_deref(), &system, worktree_cwd, process_cwd)
        }
    };

    let mut env_pairs: Vec<(&'static str, OsString)> = vec![
        ("AGY_CLI_DISABLE_AUTO_UPDATE", OsString::from("true")),
        ("PATH", path_value),
        (
            "DOCKER_HOST",
            OsString::from(r"npipe:////./pipe/disabled-pairtern"),
        ),
    ];

    for &key in BASE_ENV_KEYS {
        if let Some(v) = lookup(key) {
            env_pairs.push((key, v));
        }
    }
    if profile == EnvProfile::WorktreeDev {
        for &key in WORKTREE_BUILD_ENV_KEYS {
            if let Some(v) = lookup(key) {
                env_pairs.push((key, v));
            }
        }
    }

    Ok(env_pairs)
}

struct Client<'a> {
    exe: &'a Path,
    cwd: &'a Path,
    settings: String,
    env_profile: EnvProfile,
}

struct CallOutput {
    stdout: String,
    stderr_bytes: u64,
}

fn extract_json_str<'a>(obj: &'a serde_json::Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    for &key in keys {
        if let Some(s) = obj.get(key).and_then(Value::as_str) {
            return Some(s);
        }
    }
    None
}

fn extract_json_i32(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<i32> {
    for &key in keys {
        if let Some(v) = obj.get(key).and_then(Value::as_i64)
            && let Ok(code) = i32::try_from(v)
        {
            return Some(code);
        }
    }
    None
}

fn object_has_error_signal(obj: &serde_json::Map<String, Value>) -> bool {
    for key in ["error", "tool_error", "error_message", "error_code"] {
        if let Some(v) = obj.get(key)
            && !v.is_null()
            && !matches!(v, Value::String(s) if s.trim().is_empty())
        {
            return true;
        }
    }
    for key in [
        "is_error",
        "has_error",
        "failed",
        "denied",
        "permission_denied",
        "rejected",
        "cancelled",
        "canceled",
        "timed_out",
    ] {
        if obj.get(key).and_then(Value::as_bool) == Some(true) {
            return true;
        }
    }
    for key in ["status", "tool_status", "result_status"] {
        if let Some(s) = obj.get(key).and_then(Value::as_str) {
            let lower = s.trim().to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "error"
                    | "failed"
                    | "failure"
                    | "denied"
                    | "deny"
                    | "permission_denied"
                    | "rejected"
                    | "timeout"
                    | "timed_out"
                    | "cancelled"
                    | "canceled"
                    | "aborted"
            ) {
                return true;
            }
        }
    }
    false
}

/// Pure L2 real-time AGY NDJSON line translator to vendor-neutral L1 `ParsedMonitorEvent`.
///
/// Strictly pure: never reads system clocks or global mutable state; identical input bytes
/// always yield identical output. Never echoes raw command arguments, prompts, answers,
/// reasoning, credentials, thread IDs, absolute worktree paths, or raw error text.
/// Unknown inputs degrade safely to `Heartbeat`. Never parses shell semantics or treats
/// `result` as formal delivery.
pub fn parse_agy_live_event(line: &[u8]) -> Option<ParsedMonitorEvent> {
    let trimmed_bytes = line
        .strip_suffix(b"\r\n")
        .or_else(|| line.strip_suffix(b"\n"))
        .or_else(|| line.strip_suffix(b"\r"))
        .unwrap_or(line);
    if trimmed_bytes.is_empty() || trimmed_bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return None;
    }

    let Ok(text) = std::str::from_utf8(trimmed_bytes) else {
        return Some(ParsedMonitorEvent::new(
            None,
            MonitorEventKind::Heartbeat,
            "Activity heartbeat",
            None,
            None,
            None,
        ));
    };

    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return Some(ParsedMonitorEvent::new(
            None,
            MonitorEventKind::Heartbeat,
            "Activity heartbeat",
            None,
            None,
            None,
        ));
    };
    let Some(obj) = value.as_object() else {
        return Some(ParsedMonitorEvent::new(
            None,
            MonitorEventKind::Heartbeat,
            "Activity heartbeat",
            None,
            None,
            None,
        ));
    };

    let source_at =
        extract_json_str(obj, &["timestamp", "ts"]).and_then(|ts| Timestamp::new(ts).ok());

    let Some(event) = obj.get("event").and_then(Value::as_str) else {
        return Some(ParsedMonitorEvent::new(
            source_at,
            MonitorEventKind::Heartbeat,
            "Activity heartbeat",
            None,
            None,
            None,
        ));
    };

    match event {
        "init" => Some(ParsedMonitorEvent::new(
            source_at,
            MonitorEventKind::SessionStarted,
            "Session started",
            None,
            None,
            None,
        )),
        "error" => Some(ParsedMonitorEvent::new(
            source_at,
            MonitorEventKind::ErrorSignal,
            "Executor stream error signal",
            None,
            None,
            None,
        )),
        "result" => {
            let status = obj
                .get("result")
                .and_then(Value::as_object)
                .and_then(|r| r.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if status == "SUCCESS" {
                Some(ParsedMonitorEvent::new(
                    source_at,
                    MonitorEventKind::Agent,
                    "Executor stream finished (provisional)",
                    None,
                    None,
                    None,
                ))
            } else {
                Some(ParsedMonitorEvent::new(
                    source_at,
                    MonitorEventKind::ErrorSignal,
                    "Executor stream error signal",
                    None,
                    None,
                    None,
                ))
            }
        }
        "step_update" => {
            let Some(update) = obj.get("step_update").and_then(Value::as_object) else {
                return Some(ParsedMonitorEvent::new(
                    source_at,
                    MonitorEventKind::Heartbeat,
                    "Activity heartbeat",
                    None,
                    None,
                    None,
                ));
            };
            let step_index = update.get("step_index").and_then(Value::as_u64);
            let step_id = step_index.map(|idx| idx.to_string());
            let step_type = update
                .get("step_type")
                .and_then(Value::as_str)
                .unwrap_or("");
            let state = update.get("state").and_then(Value::as_str).unwrap_or("");
            let step_lifecycle = match state {
                "ACTIVE" => Some(MonitorStepLifecycle::Active),
                "DONE" => Some(MonitorStepLifecycle::Done),
                _ => None,
            };
            let tool_info = update.get("tool_info").and_then(Value::as_object);

            let prefix = match step_index {
                Some(idx) => format!("Step #{idx}: "),
                None => String::new(),
            };

            if object_has_error_signal(update) || tool_info.is_some_and(object_has_error_signal) {
                return Some(ParsedMonitorEvent::new(
                    source_at,
                    MonitorEventKind::ErrorSignal,
                    &format!("{prefix}step error signal"),
                    None,
                    step_id,
                    step_lifecycle,
                ));
            }

            match step_type {
                "tool" => {
                    let tool_name = update
                        .get("tool_name")
                        .and_then(Value::as_str)
                        .or_else(|| {
                            tool_info
                                .and_then(|ti| ti.get("name"))
                                .and_then(Value::as_str)
                        })
                        .unwrap_or("");
                    let params = tool_info
                        .and_then(|ti| ti.get("parameters"))
                        .and_then(Value::as_object);

                    if tool_name == "run_command" || tool_name == "command_status" {
                        let exit_code = if step_lifecycle == Some(MonitorStepLifecycle::Done) {
                            let output = tool_info.and_then(|ti| {
                                extract_json_str(ti, &["output", "Output"]).or_else(|| {
                                    ti.get("result")
                                        .and_then(Value::as_object)
                                        .and_then(|r| extract_json_str(r, &["output", "Output"]))
                                })
                            });
                            let structured_exit = tool_info.and_then(|ti| {
                                extract_json_i32(ti, &["exit_code", "ExitCode"]).or_else(|| {
                                    ti.get("result").and_then(Value::as_object).and_then(|r| {
                                        extract_json_i32(r, &["exit_code", "ExitCode"])
                                    })
                                })
                            });
                            let (code, _unknown) = parse_known_exit_code(output, structured_exit);
                            code
                        } else {
                            None
                        };
                        let summary = match (step_lifecycle, exit_code) {
                            (Some(MonitorStepLifecycle::Active), _) => {
                                format!("{prefix}running command")
                            }
                            (Some(MonitorStepLifecycle::Done), Some(code)) => {
                                format!("{prefix}command finished (exit {code})")
                            }
                            (Some(MonitorStepLifecycle::Done), None) => {
                                format!("{prefix}command finished")
                            }
                            (None, _) => format!("{prefix}command activity"),
                        };
                        Some(ParsedMonitorEvent::new(
                            source_at,
                            MonitorEventKind::Command,
                            &summary,
                            exit_code,
                            step_id,
                            step_lifecycle,
                        ))
                    } else if is_file_mutating_tool(tool_name) {
                        let safe_rel = params
                            .and_then(|p| {
                                extract_json_str(
                                    p,
                                    &["Path", "path", "TargetFile", "file_path", "AbsolutePath"],
                                )
                            })
                            .filter(|raw| is_safe_relative_path(raw));
                        let summary = match (step_lifecycle, safe_rel) {
                            (Some(MonitorStepLifecycle::Active), Some(rel)) => {
                                format!("{prefix}editing {rel}")
                            }
                            (Some(MonitorStepLifecycle::Done), Some(rel)) => {
                                format!("{prefix}edited {rel}")
                            }
                            (Some(MonitorStepLifecycle::Active), None) => {
                                format!("{prefix}editing file")
                            }
                            (Some(MonitorStepLifecycle::Done), None) => {
                                format!("{prefix}edited file")
                            }
                            (None, Some(rel)) => format!("{prefix}file edit activity {rel}"),
                            (None, None) => format!("{prefix}file edit activity"),
                        };
                        Some(ParsedMonitorEvent::new(
                            source_at,
                            MonitorEventKind::FileEdit,
                            &summary,
                            None,
                            step_id,
                            step_lifecycle,
                        ))
                    } else if is_file_reading_tool(tool_name) {
                        let safe_rel = params
                            .and_then(|p| {
                                extract_json_str(
                                    p,
                                    &["Path", "path", "TargetFile", "file_path", "AbsolutePath"],
                                )
                            })
                            .filter(|raw| is_safe_relative_path(raw));
                        let summary = match (step_lifecycle, safe_rel) {
                            (Some(MonitorStepLifecycle::Active), Some(rel)) => {
                                format!("{prefix}reading {rel}")
                            }
                            (Some(MonitorStepLifecycle::Done), Some(rel)) => {
                                format!("{prefix}read {rel}")
                            }
                            (Some(MonitorStepLifecycle::Active), None) => {
                                format!("{prefix}reading file")
                            }
                            (Some(MonitorStepLifecycle::Done), None) => {
                                format!("{prefix}read file")
                            }
                            (None, Some(rel)) => format!("{prefix}file read activity {rel}"),
                            (None, None) => format!("{prefix}file read activity"),
                        };
                        Some(ParsedMonitorEvent::new(
                            source_at,
                            MonitorEventKind::FileRead,
                            &summary,
                            None,
                            step_id,
                            step_lifecycle,
                        ))
                    } else {
                        Some(ParsedMonitorEvent::new(
                            source_at,
                            MonitorEventKind::Heartbeat,
                            &format!("{prefix}tool activity"),
                            None,
                            step_id,
                            step_lifecycle,
                        ))
                    }
                }
                "agent_response" => Some(ParsedMonitorEvent::new(
                    source_at,
                    MonitorEventKind::Agent,
                    &format!("{prefix}agent activity"),
                    None,
                    step_id,
                    step_lifecycle,
                )),
                "user_input" | "system_message" | "checkpoint" => Some(ParsedMonitorEvent::new(
                    source_at,
                    MonitorEventKind::Heartbeat,
                    &format!("{prefix}activity"),
                    None,
                    step_id,
                    step_lifecycle,
                )),
                _ => Some(ParsedMonitorEvent::new(
                    source_at,
                    MonitorEventKind::Heartbeat,
                    "Activity heartbeat",
                    None,
                    None,
                    None,
                )),
            }
        }
        _ => Some(ParsedMonitorEvent::new(
            source_at,
            MonitorEventKind::Heartbeat,
            "Activity heartbeat",
            None,
            None,
            None,
        )),
    }
}

fn scan_chunk_lines(
    slice: &[u8],
    line_buf: &mut Vec<u8>,
    line_overflowed: &mut bool,
    sink: &MonitorLiveSink,
) {
    let mut pos = 0;
    while pos < slice.len() {
        match slice[pos..].iter().position(|&b| b == b'\n') {
            Some(rel_nl) => {
                let seg = &slice[pos..pos + rel_nl];
                if *line_overflowed {
                    sink.try_send_oversized_heartbeat();
                    *line_overflowed = false;
                    line_buf.clear();
                } else if line_buf.len().saturating_add(seg.len()) > LIVE_MAX_LINE_BYTES {
                    line_buf.clear();
                    sink.try_send_oversized_heartbeat();
                } else {
                    line_buf.extend_from_slice(seg);
                    if line_buf.last() == Some(&b'\r') {
                        line_buf.pop();
                    }
                    if !line_buf.is_empty() {
                        sink.try_send_line(std::mem::take(line_buf));
                    }
                }
                pos += rel_nl + 1;
            }
            None => {
                let seg = &slice[pos..];
                if !*line_overflowed {
                    if line_buf.len().saturating_add(seg.len()) > LIVE_MAX_LINE_BYTES {
                        *line_overflowed = true;
                        line_buf.clear();
                    } else {
                        line_buf.extend_from_slice(seg);
                    }
                }
                break;
            }
        }
    }
}

/// Incrementally reads a stream in 8 KiB chunks while preserving exact `take(limit + 1)`
/// limits, raw bytes, and error semantics. When `live_sink` is `Some`, scans lines up to
/// 64 KiB across chunks and forwards via non-blocking `try_send` (oversized lines emit a
/// heartbeat only; raw bytes remain completely intact).
pub fn drain_stream_incremental<R: Read>(
    stream: R,
    limit: u64,
    live_sink: Option<&MonitorLiveSink>,
) -> Check<Vec<u8>> {
    let mut limited = stream.take(limit + 1);
    let mut bytes = Vec::new();
    let mut chunk = [0u8; LIVE_READ_CHUNK_BYTES];
    let mut line_buf = Vec::new();
    let mut line_overflowed = false;

    loop {
        match limited.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let slice = &chunk[..n];
                bytes.extend_from_slice(slice);
                if bytes.len() as u64 > limit {
                    return Err("provider_limit");
                }
                if let Some(sink) = live_sink {
                    scan_chunk_lines(slice, &mut line_buf, &mut line_overflowed, sink);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err("provider_io"),
        }
    }

    if let Some(sink) = live_sink {
        if line_overflowed {
            sink.try_send_oversized_heartbeat();
        } else if !line_buf.is_empty() {
            if line_buf.last() == Some(&b'\r') {
                line_buf.pop();
            }
            if !line_buf.is_empty() {
                sink.try_send_line(line_buf);
            }
        }
    }

    Ok(bytes)
}

fn drain(stream: impl Read, limit: u64) -> Check<Vec<u8>> {
    drain_stream_incremental(stream, limit, None)
}

fn has_minimal_stderr_warning(stderr_text: &str) -> bool {
    let lower = stderr_text.to_ascii_lowercase();
    [
        "agy_error",
        "denied",
        "permission",
        "invalid",
        "fallback",
        "unauthorized",
        "billing",
        "quota",
        "forbidden",
        "failed",
        "failure",
        "error",
        "timeout",
        "timed out",
        "timed_out",
        "deadline exceeded",
    ]
    .iter()
    .any(|w| lower.contains(w))
}

/// Evaluates bounded stderr bytes for Worktree vs Minimal mode.
///
/// In Worktree mode, broad stderr substring matching is deliberately removed; size bounds,
/// UTF-8 validity, process timeouts, nonzero exits, and structured NDJSON stream validation
/// govern acceptance instead.
pub(crate) fn evaluate_stderr_policy(is_worktree_mode: bool, stderr_bytes: &[u8]) -> Check<u64> {
    let text = std::str::from_utf8(stderr_bytes).map_err(|_| "provider_encoding")?;
    if !is_worktree_mode {
        require(!has_minimal_stderr_warning(text), "provider_warning")?;
    }
    Ok(stderr_bytes.len() as u64)
}

impl Client<'_> {
    fn call_with_meta(
        &self,
        args: &[&str],
        input: Option<Vec<u8>>,
        seconds: u64,
        live_sink: Option<MonitorLiveSink>,
    ) -> Check<CallOutput> {
        let process_cwd = env::current_dir().ok();
        let env_pairs = build_client_env_from_lookup(
            self.env_profile,
            self.cwd,
            process_cwd.as_deref(),
            |key| env::var_os(key),
        )?;
        let mut cmd = Command::new(self.exe);
        cmd.current_dir(self.cwd)
            .args(args)
            .env_clear()
            .creation_flags(0x08000000)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in env_pairs {
            cmd.env(key, value);
        }
        let deadline = Instant::now() + Duration::from_secs(seconds);
        let mut child = cmd.spawn().map_err(|_| "provider_launch")?;
        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let is_worktree = self.env_profile == EnvProfile::WorktreeDev;
        let result = (|| {
            let out = tx.clone();
            thread::Builder::new()
                .spawn(move || {
                    let _ = out.send((
                        0,
                        drain_stream_incremental(stdout, STDOUT_BYTE_LIMIT, live_sink.as_ref()),
                    ));
                })
                .map_err(|_| "reader")?;
            let err = tx.clone();
            thread::Builder::new()
                .spawn(move || {
                    let _ = err.send((1, drain(stderr, STDERR_BYTE_LIMIT)));
                })
                .map_err(|_| "reader")?;
            thread::Builder::new()
                .spawn(move || {
                    let wrote = stdin.write_all(&input.unwrap_or_default());
                    drop(stdin);
                    let _ = tx.send((2, wrote.map(|_| vec![]).map_err(|_| "provider_io")));
                })
                .map_err(|_| "writer")?;
            let mut output = String::new();
            let mut stderr_bytes = 0u64;
            for _ in 0..3 {
                let (kind, bytes) = rx
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .map_err(|err| match err {
                        RecvTimeoutError::Timeout => "provider_timeout",
                        RecvTimeoutError::Disconnected => "provider_io",
                    })?;
                let raw = bytes?;
                if kind == 0 {
                    output = String::from_utf8(raw).map_err(|_| "provider_encoding")?;
                } else if kind == 1 {
                    stderr_bytes = evaluate_stderr_policy(is_worktree, &raw)?;
                }
            }
            loop {
                if let Some(status) = child.try_wait().map_err(|_| "provider_io")? {
                    require(status.success(), "provider_exit")?;
                    return Ok(CallOutput {
                        stdout: output,
                        stderr_bytes,
                    });
                }
                require(Instant::now() < deadline, "provider_timeout")?;
                thread::sleep(Duration::from_millis(20));
            }
        })();
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        result
    }

    fn call(
        &self,
        args: &[&str],
        input: Option<Vec<u8>>,
        seconds: u64,
        live_sink: Option<MonitorLiveSink>,
    ) -> Check<String> {
        self.call_with_meta(args, input, seconds, live_sink)
            .map(|o| o.stdout)
    }

    fn preflight(&self, expected_version: &str) -> Check<()> {
        let args = preflight_cli_args();
        require(
            self.call(&args, None, 30, None)?.trim() == expected_version,
            "provider_version",
        )
    }

    fn propose(&self, prompt: &str, live_sink: Option<MonitorLiveSink>) -> Check<Proposal> {
        let mut bytes = serde_json::to_vec(&json!({"event":"user","message":{"content":prompt}}))
            .map_err(|_| "prompt")?;
        bytes.push(b'\n');
        let args = proposal_invocation_args(&self.settings);
        let response = self.call(&args, Some(bytes), 260, live_sink)?;
        require(
            fs::read_dir(self.cwd).is_ok_and(|mut r| r.next().is_none()),
            "workspace_changed",
        )?;
        parse(&response, self.cwd)
    }
}

fn parse(stream: &str, cwd: &Path) -> Check<Proposal> {
    let (text, total_tokens) = validate_strict_proposal_stream(stream, MODEL, cwd, MAX_ANSWER)?;
    Ok(Proposal {
        text,
        model: MODEL.into(),
        total_tokens,
    })
}

fn decode_hash(s: &str) -> Check<[u8; 32]> {
    require(is_lower_hex(s, 64), "host_pin")?;
    let mut bytes = [0; 32];
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).map_err(|_| "host_pin")?;
    }
    Ok(bytes)
}

fn load_profile_from_home(home: &Path) -> Check<(PathBuf, Profile)> {
    let root = home.join(".pairtern-live");
    let path = root.join("live.json");
    require(
        trusted_path(&path)
            && fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() <= MAX_PROFILE_BYTES),
        "profile_missing",
    )?;
    let bytes = fs::read(&path).map_err(|_| "profile")?;
    let profile = parse_profile_bytes(&bytes)?;
    Ok((root, profile))
}

/// Only a trusted local caller supplies the process environment and private home.
fn launch_inner(
    base: &Path,
    prompt: Option<&str>,
    mode: &str,
    register_known_store: bool,
) -> Check<Option<HandoffStartReport>> {
    let raw = variable("CODEX_THREAD_ID")?;
    let binding = OriginBinding::resolve(Some(&raw)).map_err(|_| "origin_invalid")?;
    let home = PathBuf::from(variable("USERPROFILE")?);
    let (root, profile) = load_profile_from_home(&home)?;
    let vars: Vec<_> = BASE_ENV_KEYS
        .iter()
        .filter_map(|k| env::var(k).ok().map(|v| (*k, v)))
        .collect();
    let mut environment: Vec<_> = vars.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let system = variable("SYSTEMROOT")?;
    let search = format!("{system}\\System32;{system}");
    environment.push(("PATH", &search));
    let policy = TrustedLaunchPolicy {
        executable: &profile.codex,
        directory: root.to_str().ok_or("profile")?,
        sha256: decode_hash(&profile.codex_sha256)?,
        environment: &environment,
    };
    let _host = policy.verify().ok_or("host_changed")?;
    let exe = Path::new(&profile.agy);
    let _agy = verify_agy_pin(exe, &profile.agy_sha512)?;
    let run = crate::workflow::generate_run_id("dev").map_err(|_| "run_id")?;
    let work = root.join(run.as_str());
    check_context_for_mode(&home, &root, ContextMode::Proposal)?;
    fs::create_dir(&work).map_err(|_| "worker_directory")?;
    let client = Client {
        exe,
        cwd: &work,
        settings: settings(),
        env_profile: EnvProfile::Minimal,
    };
    let result = (|| {
        client.preflight(profile.expected_agy_version())?;
        let Some(prompt) = prompt else {
            return Ok(None);
        };
        let on_run_created = if register_known_store {
            let home_for_reg = home.clone();
            Some(Box::new(move |store_base: &Path| {
                crate::monitor_stores::spawn_register_known_store(
                    home_for_reg,
                    store_base.to_path_buf(),
                );
            }) as crate::development::OnRunCreatedHook)
        } else {
            None
        };
        let monitor = MonitorLaunchSpec {
            mode: mode.to_string(),
            orchestrator: MonitorActor::sanitized("codex", "Codex", None),
            executor: MonitorActor::sanitized("gemini", "Gemini", Some(MODEL)),
            workspace_label: None,
            task_code: None,
            task_title: None,
            allowed: None,
            timeout_secs: Some(260),
            line_parser: Some(parse_agy_live_event),
            session_config: None,
            session_hooks: None,
            on_run_created,
        };
        let job = Job::MonitoredLive {
            prompt,
            monitor,
            worker: Box::new(|text, live_sink| client.propose(text, live_sink)),
        };
        crate::development::start_bound(base, &binding, run, job, |request| {
            NativeTransport(policy).send(request)
        })
        .map(Some)
        .map_err(|_| "handoff_interrupted_check_pending")
    })();
    let _ = fs::remove_dir(&work);
    result
}

pub fn develop(base: &Path, prompt: &str) -> Check<HandoffStartReport> {
    develop_with_store_registration(base, prompt, false)
}

pub fn develop_with_store_registration(
    base: &Path,
    prompt: &str,
    register_known_store: bool,
) -> Check<HandoffStartReport> {
    require(
        !prompt.trim().is_empty() && prompt.len() <= MAX_PROMPT,
        "invalid_prompt",
    )?;
    launch_inner(base, Some(prompt), "develop", register_known_store)?.ok_or("missing_delivery")
}

pub fn develop_bundle(base: &Path, prompt: &str) -> Check<HandoffStartReport> {
    develop_bundle_with_store_registration(base, prompt, false)
}

pub fn develop_bundle_with_store_registration(
    base: &Path,
    prompt: &str,
    register_known_store: bool,
) -> Check<HandoffStartReport> {
    require(
        !prompt.trim().is_empty() && prompt.len() <= MAX_PROMPT,
        "invalid_prompt",
    )?;
    launch_inner(base, Some(prompt), "bundle", register_known_store)?.ok_or("missing_delivery")
}

pub fn doctor() -> Check<()> {
    launch_inner(Path::new("."), None, "doctor", false).map(|_| ())
}

/// Offline helper that executes a monitored proposal (`develop` or `bundle`) with injected
/// worker and transport closures, exercising the exact monitor sidecar lifecycle without
/// contacting any real AI provider.
#[allow(clippy::too_many_arguments)]
pub fn execute_proposal_monitored_with_deps<W, S>(
    base: &Path,
    origin: &OriginBinding,
    run_id: crate::RunId,
    mode: &str,
    prompt: &str,
    orchestrator: MonitorActor,
    executor: MonitorActor,
    worker: W,
    send: S,
) -> Result<HandoffStartReport, &'static str>
where
    W: FnOnce(&str, Option<MonitorLiveSink>) -> Result<Proposal, &'static str>,
    S: FnOnce(crate::trusted::VerifiedQueueRequest) -> crate::trusted::TransportObservation,
{
    execute_proposal_monitored_with_on_run_created(
        base,
        origin,
        run_id,
        mode,
        prompt,
        orchestrator,
        executor,
        None::<fn(&Path)>,
        worker,
        send,
    )
}

/// Offline helper that executes a monitored proposal (`develop` or `bundle`) with an optional
/// post-`create_run` callback invoked before the worker begins (used to verify Scheme B
/// asynchronous explicit-store registration offline).
#[allow(clippy::too_many_arguments)]
pub fn execute_proposal_monitored_with_on_run_created<W, S, R>(
    base: &Path,
    origin: &OriginBinding,
    run_id: crate::RunId,
    mode: &str,
    prompt: &str,
    orchestrator: MonitorActor,
    executor: MonitorActor,
    on_run_created: Option<R>,
    worker: W,
    send: S,
) -> Result<HandoffStartReport, &'static str>
where
    W: FnOnce(&str, Option<MonitorLiveSink>) -> Result<Proposal, &'static str>,
    S: FnOnce(crate::trusted::VerifiedQueueRequest) -> crate::trusted::TransportObservation,
    R: FnOnce(&Path) + Send + 'static,
{
    require(
        !prompt.trim().is_empty() && prompt.len() <= MAX_PROMPT,
        "invalid_prompt",
    )?;
    let monitor = MonitorLaunchSpec {
        mode: mode.to_string(),
        orchestrator,
        executor,
        workspace_label: None,
        task_code: None,
        task_title: None,
        allowed: None,
        timeout_secs: Some(260),
        line_parser: Some(parse_agy_live_event),
        session_config: None,
        session_hooks: None,
        on_run_created: on_run_created
            .map(|cb| Box::new(cb) as crate::development::OnRunCreatedHook),
    };
    let job = Job::MonitoredLive {
        prompt,
        monitor,
        worker: Box::new(worker),
    };
    crate::development::start_bound(base, origin, run_id, job, send)
        .map_err(|_| "handoff_interrupted_check_pending")
}

/// Offline helper that executes a monitored proposal with custom `MonitorSessionConfig` and
/// `MonitorSessionHooks` so barrier/fault-injection tests can verify full `start_job` path
/// isolation deterministically without real AI providers or sleeps.
#[allow(clippy::too_many_arguments)]
pub fn execute_proposal_monitored_with_hooks<W, S>(
    base: &Path,
    origin: &OriginBinding,
    run_id: crate::RunId,
    mode: &str,
    prompt: &str,
    orchestrator: MonitorActor,
    executor: MonitorActor,
    session_config: MonitorSessionConfig,
    session_hooks: MonitorSessionHooks,
    worker: W,
    send: S,
) -> Result<HandoffStartReport, &'static str>
where
    W: FnOnce(&str, Option<MonitorLiveSink>) -> Result<Proposal, &'static str>,
    S: FnOnce(crate::trusted::VerifiedQueueRequest) -> crate::trusted::TransportObservation,
{
    require(
        !prompt.trim().is_empty() && prompt.len() <= MAX_PROMPT,
        "invalid_prompt",
    )?;
    let monitor = MonitorLaunchSpec {
        mode: mode.to_string(),
        orchestrator,
        executor,
        workspace_label: None,
        task_code: None,
        task_title: None,
        allowed: None,
        timeout_secs: Some(260),
        line_parser: Some(parse_agy_live_event),
        session_config: Some(session_config),
        session_hooks: Some(session_hooks),
        on_run_created: None,
    };
    let job = Job::MonitoredLive {
        prompt,
        monitor,
        worker: Box::new(worker),
    };
    crate::development::start_bound(base, origin, run_id, job, send)
        .map_err(|_| "handoff_interrupted_check_pending")
}

fn hash_file_sha512_readonly(path: &Path) -> Option<String> {
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || is_reparse_or_symlink(&meta) {
        return None;
    }
    let mut hasher = Sha512::new();
    io::copy(&mut file, &mut hasher).ok()?;
    Some(format!("{:x}", hasher.finalize()))
}

fn hash_file_sha256_readonly(path: &Path) -> Option<String> {
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || is_reparse_or_symlink(&meta) {
        return None;
    }
    let mut hasher = Sha256::new();
    io::copy(&mut file, &mut hasher).ok()?;
    Some(format!("{:x}", hasher.finalize()))
}

/// Inspects candidate executable paths and computes SHA-512/SHA-256 digests strictly by reading
/// file bytes without executing any unknown programs, without writing `live.json`, and without
/// querying accounts, logins, usage, quota, or available models.
pub fn inspect_profile_candidates(
    search_dirs: &[PathBuf],
    existing_profile_bytes: Option<&[u8]>,
) -> Value {
    let existing = existing_profile_bytes.and_then(|b| parse_profile_bytes(b).ok());

    let mut seen_agy: BTreeSet<Vec<String>> = BTreeSet::new();
    let mut seen_codex: BTreeSet<Vec<String>> = BTreeSet::new();
    let mut seen_git: BTreeSet<Vec<String>> = BTreeSet::new();
    let mut agy_candidates: Vec<Value> = Vec::new();
    let mut codex_candidates: Vec<Value> = Vec::new();
    let mut git_candidates: Vec<Value> = Vec::new();

    for dir in search_dirs {
        let Some(_) = normalize_drive_path_components(dir) else {
            continue;
        };
        if !is_clean_trusted_path(dir) {
            continue;
        }
        let agy_path = dir.join("agy.exe");
        if is_clean_trusted_path(&agy_path)
            && let Some(norm) = normalize_drive_path_components(&agy_path)
            && seen_agy.insert(norm)
            && let Some(sha512) = hash_file_sha512_readonly(&agy_path)
        {
            let path_str = agy_path.to_string_lossy().into_owned();
            let matches_existing_pin = existing
                .as_ref()
                .is_some_and(|p| p.agy.eq_ignore_ascii_case(&path_str) && p.agy_sha512 == sha512);
            let version = if matches_existing_pin {
                existing
                    .as_ref()
                    .map(|p| p.expected_agy_version().to_string())
            } else {
                None
            };
            agy_candidates.push(json!({
                "path": path_str,
                "sha512": sha512,
                "version": version,
                "matches_existing_pin": matches_existing_pin,
                "version_confirmation_required": !matches_existing_pin,
            }));
        }

        let codex_path = dir.join("codex.exe");
        if is_clean_trusted_path(&codex_path)
            && let Some(norm) = normalize_drive_path_components(&codex_path)
            && seen_codex.insert(norm)
            && let Some(sha256) = hash_file_sha256_readonly(&codex_path)
        {
            let path_str = codex_path.to_string_lossy().into_owned();
            let matches_existing_pin = existing.as_ref().is_some_and(|p| {
                p.codex.eq_ignore_ascii_case(&path_str) && p.codex_sha256 == sha256
            });
            codex_candidates.push(json!({
                "path": path_str,
                "sha256": sha256,
                "matches_existing_pin": matches_existing_pin,
            }));
        }

        let git_path = dir.join("git.exe");
        if is_clean_trusted_path(&git_path)
            && let Some(norm) = normalize_drive_path_components(&git_path)
            && seen_git.insert(norm)
            && let Some(sha256) = hash_file_sha256_readonly(&git_path)
        {
            let path_str = git_path.to_string_lossy().into_owned();
            let matches_existing_pin = existing.as_ref().is_some_and(|p| {
                p.git
                    .as_deref()
                    .is_some_and(|g| g.eq_ignore_ascii_case(&path_str))
                    && p.git_sha256.as_deref() == Some(sha256.as_str())
            });
            git_candidates.push(json!({
                "path": path_str,
                "sha256": sha256,
                "matches_existing_pin": matches_existing_pin,
            }));
        }
    }

    let template_agy = agy_candidates
        .first()
        .and_then(|v| v["path"].as_str())
        .unwrap_or("<absolute path to agy.exe>");
    let template_agy_sha512 = agy_candidates
        .first()
        .and_then(|v| v["sha512"].as_str())
        .unwrap_or("<128 lowercase hex digits>");
    let template_agy_version = agy_candidates
        .first()
        .and_then(|v| v["version"].as_str())
        .unwrap_or("<confirm manually via agy --version after verifying installer/signature>");
    let template_codex = codex_candidates
        .first()
        .and_then(|v| v["path"].as_str())
        .unwrap_or("<absolute path to codex.exe>");
    let template_codex_sha256 = codex_candidates
        .first()
        .and_then(|v| v["sha256"].as_str())
        .unwrap_or("<64 lowercase hex digits>");

    json!({
        "ok": true,
        "action": "doctor",
        "mode": "print_profile",
        "saved": false,
        "trusted": false,
        "executed_unknown_programs": false,
        "profile_path_hint": r"%USERPROFILE%\.pairtern-live\live.json",
        "candidates": {
            "agy": agy_candidates,
            "codex": codex_candidates,
            "git": git_candidates,
        },
        "profile_template": {
            "agy": template_agy,
            "agy_sha512": template_agy_sha512,
            "agy_version": template_agy_version,
            "codex": template_codex,
            "codex_sha256": template_codex_sha256,
        },
        "delivery_outcome": "unknown",
        "notification_status": "unknown",
        "review_status": "unknown",
        "ack_status": "unknown",
    })
}

/// Produces candidate paths and executable hashes/version for `pairtern handoff doctor --print-profile`
/// without trusting, saving, or executing unknown programs and without querying accounts/quota/models.
pub fn print_profile() -> Check<Value> {
    let process_cwd = env::current_dir().ok();
    let proc_norm = process_cwd
        .as_deref()
        .and_then(normalize_drive_path_components);
    let mut dirs: Vec<PathBuf> = Vec::new();

    if let Ok(home) = env::var("USERPROFILE") {
        let home_path = PathBuf::from(&home);
        let existing_path = home_path.join(".pairtern-live").join("live.json");
        let existing_bytes = if is_clean_trusted_path(&existing_path)
            && fs::metadata(&existing_path)
                .is_ok_and(|m| m.is_file() && m.len() <= MAX_PROFILE_BYTES)
        {
            fs::read(&existing_path).ok()
        } else {
            None
        };
        if let Some(ref bytes) = existing_bytes
            && let Ok(parsed) = parse_profile_bytes(bytes)
        {
            for raw in [
                Some(parsed.agy.as_str()),
                Some(parsed.codex.as_str()),
                parsed.git.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                if let Some(parent) = Path::new(raw).parent() {
                    dirs.push(parent.to_path_buf());
                }
            }
        }
        if let Ok(local_app) = env::var("LOCALAPPDATA") {
            let la = PathBuf::from(local_app);
            dirs.push(la.join("Programs").join("Antigravity").join("bin"));
            dirs.push(la.join("Programs").join("Codex"));
        }
        for key in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Ok(pf) = env::var(key) {
                let p = PathBuf::from(pf);
                dirs.push(p.join("Git").join("cmd"));
                dirs.push(p.join("Git").join("mingw64").join("bin"));
            }
        }
        if let Some(raw_path) = env::var_os("PATH") {
            for entry in env::split_paths(&raw_path) {
                let Some(norm) = normalize_drive_path_components(&entry) else {
                    continue;
                };
                if let Some(ref pn) = proc_norm
                    && norm == *pn
                {
                    continue;
                }
                dirs.push(entry);
            }
        }
        return Ok(inspect_profile_candidates(&dirs, existing_bytes.as_deref()));
    }

    Err("environment_missing")
}

pub(super) struct LiveProfileContext<'a> {
    pub agy_exe: &'a Path,
    pub agy_sha512: &'a str,
    pub git_pin: Option<(&'a Path, &'a str)>,
}

pub(super) fn run_with_live_profile<T>(
    extra_context_dir: Option<&Path>,
    run: &crate::RunId,
    action: impl FnOnce(
        LiveProfileContext<'_>,
        Box<
            dyn FnOnce(crate::trusted::VerifiedQueueRequest) -> crate::trusted::TransportObservation
                + '_,
        >,
    ) -> Check<T>,
) -> Check<T> {
    let home = PathBuf::from(variable("USERPROFILE")?);
    let (root, profile) = load_profile_from_home(&home)?;
    let vars: Vec<_> = BASE_ENV_KEYS
        .iter()
        .filter_map(|k| env::var(k).ok().map(|v| (*k, v)))
        .collect();
    let mut environment: Vec<_> = vars.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let system = variable("SYSTEMROOT")?;
    let search = format!("{system}\\System32;{system}");
    environment.push(("PATH", &search));
    let policy = TrustedLaunchPolicy {
        executable: &profile.codex,
        directory: root.to_str().ok_or("profile")?,
        sha256: decode_hash(&profile.codex_sha256)?,
        environment: &environment,
    };
    let _host = policy.verify().ok_or("host_changed")?;
    let exe = Path::new(&profile.agy);
    let _agy = verify_agy_pin(exe, &profile.agy_sha512)?;
    check_context_for_mode(&home, &root, ContextMode::Proposal)?;
    if let Some(dir) = extra_context_dir {
        check_context_for_mode(&home, dir, ContextMode::Worktree)?;
    }
    let preflight_dir = root.join(run.as_str());
    fs::create_dir(&preflight_dir).map_err(|_| "worker_directory")?;
    let preflight_result = {
        let client = Client {
            exe,
            cwd: &preflight_dir,
            settings: settings(),
            env_profile: EnvProfile::Minimal,
        };
        client.preflight(profile.expected_agy_version())
    };
    let _ = fs::remove_dir(&preflight_dir);
    preflight_result?;
    let ctx = LiveProfileContext {
        agy_exe: exe,
        agy_sha512: &profile.agy_sha512,
        git_pin: profile.git_pin(),
    };
    action(
        ctx,
        Box::new(move |request| NativeTransport(policy).send(request)),
    )
}

pub(super) fn is_clean_trusted_path(path: &Path) -> bool {
    !path
        .components()
        .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
        && trusted_path(path)
}

fn verify_agy_pin(exe: &Path, expected_sha512: &str) -> Check<File> {
    require(is_lower_hex(expected_sha512, 128), "invalid_pin")?;
    require(
        is_clean_trusted_path(exe) && exe.file_name().and_then(|n| n.to_str()) == Some("agy.exe"),
        "provider_path",
    )?;
    // Hold a FILE_SHARE_READ-only handle through launch to prevent write/delete replacement.
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(exe)
        .map_err(|_| "provider_unavailable")?;
    let meta = file.metadata().map_err(|_| "provider_unavailable")?;
    require(
        meta.is_file() && meta.file_attributes() & 0x400 == 0,
        "provider_path",
    )?;
    let mut digest = Sha512::new();
    io::copy(&mut file, &mut digest).map_err(|_| "provider_read")?;
    require(
        format!("{:x}", digest.finalize()) == expected_sha512,
        "provider_changed",
    )?;
    Ok(file)
}

fn map_stream_error(err: ExecutionError) -> &'static str {
    match err {
        ExecutionError::EmptyNdjson
        | ExecutionError::MalformedNdjsonLine { .. }
        | ExecutionError::UnknownEnvelope { .. }
        | ExecutionError::UnknownEnvelopeField { .. } => "stream_invalid",
        ExecutionError::StreamErrorEvent { .. } => "provider_error",
        ExecutionError::MissingInit
        | ExecutionError::DuplicateInit { .. }
        | ExecutionError::InvalidInitPayload { .. }
        | ExecutionError::InvalidSessionUuid(_)
        | ExecutionError::SessionMismatch { .. }
        | ExecutionError::ModelMismatch { .. }
        | ExecutionError::CwdMismatch { .. } => "provider_binding",
        ExecutionError::InvalidStepUpdate { .. }
        | ExecutionError::InvalidStepState { .. }
        | ExecutionError::InvalidStepType { .. }
        | ExecutionError::MissingToolIdentity { .. }
        | ExecutionError::InconsistentToolIdentity { .. }
        | ExecutionError::UnpairedToolDone { .. }
        | ExecutionError::DuplicateToolActive { .. }
        | ExecutionError::StepTypeMismatch { .. }
        | ExecutionError::ToolIdentityMismatch { .. }
        | ExecutionError::StepUpdateAfterDone { .. }
        | ExecutionError::StepError { .. }
        | ExecutionError::UnfinishedStep { .. } => "unexpected_step",
        ExecutionError::MissingResult
        | ExecutionError::DuplicateResult { .. }
        | ExecutionError::PostTerminalEvent { .. }
        | ExecutionError::InvalidResultPayload { .. }
        | ExecutionError::NonSuccessResultStatus { .. }
        | ExecutionError::InvalidFinishedReason { .. } => "result_invalid",
        ExecutionError::ConflictingControlRequest { .. } => "control_request_rejected",
        _ => "stream_invalid",
    }
}

pub(super) struct CapturedAgyOutput {
    pub ndjson: String,
    pub stderr_bytes: u64,
}

pub(super) struct CaptureFailure {
    pub code: &'static str,
    pub validated_session: Option<String>,
}

/// Opt-in, low-level one-turn AGY worktree capture for a trusted Windows host.
///
/// The caller supplies an already-approved absolute pinned `agy.exe` path, lowercase
/// SHA-512 digest, approved existing absolute worktree `cwd`, one bounded nonblank prompt,
/// and a timeout in `1..=2700` seconds. Returns the exact captured NDJSON stream only when
/// the child exits cleanly within bounds and passes strict H3 stream validation.
///
/// Cleanup limitation: on failure or timeout, only the direct `agy.exe` child process is
/// terminated and reaped (no Windows Job Object for detached descendants).
pub fn capture_agy(
    exe: &Path,
    sha512: &str,
    cwd: &Path,
    prompt: &str,
    timeout_secs: u64,
) -> Result<String, &'static str> {
    capture_agy_with_meta(exe, sha512, cwd, prompt, timeout_secs, None)
        .map(|out| out.ndjson)
        .map_err(|err| err.code)
}

pub(super) fn capture_agy_with_meta(
    exe: &Path,
    sha512: &str,
    cwd: &Path,
    prompt: &str,
    timeout_secs: u64,
    live_sink: Option<MonitorLiveSink>,
) -> Result<CapturedAgyOutput, CaptureFailure> {
    let fail = |code: &'static str| CaptureFailure {
        code,
        validated_session: None,
    };
    require(
        !prompt.trim().is_empty() && prompt.len() <= MAX_PROMPT,
        "invalid_prompt",
    )
    .map_err(fail)?;
    require(
        (MIN_CAPTURE_TIMEOUT_SECS..=MAX_CAPTURE_TIMEOUT_SECS).contains(&timeout_secs),
        "invalid_timeout",
    )
    .map_err(fail)?;
    require(
        is_clean_trusted_path(cwd) && fs::symlink_metadata(cwd).is_ok_and(|m| m.is_dir()),
        "workspace_path",
    )
    .map_err(fail)?;
    let cwd_str = cwd.to_str().ok_or_else(|| fail("workspace_path"))?;
    let _pin = verify_agy_pin(exe, sha512).map_err(fail)?;

    let mut input = serde_json::to_vec(&json!({"event":"user","message":{"content":prompt}}))
        .map_err(|_| fail("prompt"))?;
    input.push(b'\n');

    let client = Client {
        exe,
        cwd,
        settings: worktree_settings(),
        env_profile: EnvProfile::WorktreeDev,
    };
    let args = worktree_invocation_args(&client.settings);
    let captured = client
        .call_with_meta(&args, Some(input), timeout_secs, live_sink)
        .map_err(fail)?;

    if let Err(err) = validate_captured_stream(&captured.stdout, None, MODEL, cwd_str) {
        let validated_session = extract_validated_init_session(&captured.stdout, MODEL, cwd_str)
            .map(|s| s.as_str().to_string());
        return Err(CaptureFailure {
            code: map_stream_error(err),
            validated_session,
        });
    }

    Ok(CapturedAgyOutput {
        ndjson: captured.stdout,
        stderr_bytes: captured.stderr_bytes,
    })
}

#[cfg(test)]
mod stream_tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;

    fn init_line() -> String {
        json!({
            "event": "init",
            "conversation_id": "a",
            "init": {
                "model": MODEL,
                "permission_mode": "strict",
                "cwd": "work"
            }
        })
        .to_string()
    }

    fn result_line(conversation_id: &str) -> String {
        json!({
            "event": "result",
            "result": {
                "conversation_id": conversation_id,
                "status": "SUCCESS",
                "response": " sample ",
                "usage": { "total_tokens": 37 }
            }
        })
        .to_string()
    }

    #[test]
    fn parses_success_trimmed_text_and_usage() {
        let stream = format!("{}\n{}", init_line(), result_line("a"));
        let proposal = parse(&stream, Path::new("work")).expect("valid stream should parse");
        assert_eq!(proposal.text, "sample");
        assert_eq!(proposal.total_tokens, Some(37));
    }

    #[test]
    fn rejects_wrong_result_session() {
        let stream = format!("{}\n{}", init_line(), result_line("b"));
        assert!(parse(&stream, Path::new("work")).is_err());
    }

    #[test]
    fn rejects_duplicate_final_result() {
        let stream = format!(
            "{}\n{}\n{}",
            init_line(),
            result_line("a"),
            result_line("a")
        );
        assert!(parse(&stream, Path::new("work")).is_err());
    }

    #[test]
    fn rejects_intervening_tool_call_step_update() {
        let step = json!({
            "event": "step_update",
            "step_update": {
                "step_type": "agent_response",
                "state": "DONE",
                "tool_calls": [{ "name": "command" }]
            }
        })
        .to_string();
        let stream = format!("{}\n{}\n{}", init_line(), step, result_line("a"));
        assert!(parse(&stream, Path::new("work")).is_err());
    }

    #[test]
    fn strict_proposal_rejects_p0b_controls_and_preserves_usage_metadata_and_harmless_prose() {
        // Exact P0-B counterexample inside result.
        let both = format!(
            "{}\n{}",
            init_line(),
            json!({
                "event": "result",
                "result": {
                    "conversation_id": "a",
                    "status": "SUCCESS",
                    "response": "fixture",
                    "payment": { "confirmation_required": true },
                    "approval_request": true
                }
            })
        );
        assert_eq!(
            parse(&both, Path::new("work")),
            Err("control_request_rejected")
        );

        // Each field separately, aliases, nested metadata, and explicit erroneous controls.
        for bad_res in [
            json!({"conversation_id": "a", "status": "SUCCESS", "response": "ok", "payment": {"confirmation_required": true}}),
            json!({"conversation_id": "a", "status": "SUCCESS", "response": "ok", "approval_request": true}),
            json!({"conversation_id": "a", "status": "SUCCESS", "response": "ok", "approval_request": false}),
            json!({"conversation_id": "a", "status": "SUCCESS", "response": "ok", "payment": null}),
            json!({"conversation_id": "a", "status": "SUCCESS", "response": "ok", "metadata": {"paymentRequired": true}}),
            json!({"conversation_id": "a", "status": "SUCCESS", "response": "ok", "items": [{"confirmationRequired": true}]}),
            json!({"conversation_id": "a", "status": "SUCCESS", "response": "ok", "useG1Credits": true}),
            json!({"conversation_id": "a", "status": "SUCCESS", "response": "ok", "retry": true}),
            json!({"conversation_id": "a", "status": "SUCCESS", "response": "ok", "paid_fallback": true}),
        ] {
            let stream = format!(
                "{}\n{}",
                init_line(),
                json!({"event": "result", "result": bad_res})
            );
            assert_eq!(
                parse(&stream, Path::new("work")),
                Err("control_request_rejected"),
                "strict proposal must reject {bad_res}"
            );
        }

        // Duplicate JSON keys rejected.
        let dup = format!(
            "{}\n{{\"event\":\"result\",\"result\":{{\"conversation_id\":\"a\",\"status\":\"FAILED\",\"status\":\"SUCCESS\",\"response\":\"ok\"}}}}",
            init_line()
        );
        assert_eq!(parse(&dup, Path::new("work")), Err("stream_invalid"));

        // Ambiguous event or metadata-only stream never produces Ok.
        let ambig = format!(
            "{}\n{{\"event\":\"approval_request\",\"conversation_id\":\"a\"}}\n{}",
            init_line(),
            result_line("a")
        );
        assert_eq!(parse(&ambig, Path::new("work")), Err("unexpected_event"));
        let meta_only = format!(
            "{}\n{{\"event\":\"metadata\",\"conversation_id\":\"a\",\"metadata\":{{\"latency_ms\":5}}}}",
            init_line()
        );
        assert_eq!(parse(&meta_only, Path::new("work")), Err("missing_result"));

        // Normal usage, benign metadata, and harmless billing prose remain valid.
        let valid = format!(
            "{}\n{}\n{}",
            init_line(),
            json!({"event": "metadata", "conversation_id": "a", "metadata": {"client_version": "1.7.0"}}),
            json!({
                "event": "result",
                "conversation_id": "a",
                "result": {
                    "conversation_id": "a",
                    "status": "SUCCESS",
                    "response": "Fixed billing prose; no payment or approval_request needed. 0 errors.",
                    "finished_reason": "stop",
                    "usage": { "total_tokens": 55, "input_tokens": 40, "output_tokens": 15 },
                    "metadata": { "latency_ms": 11 }
                }
            })
        );
        let prop = parse(&valid, Path::new("work")).expect("benign strict proposal must pass");
        assert_eq!(prop.total_tokens, Some(55));
        assert!(prop.text.contains("billing"));
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;
    #[test]
    fn bootstrap_profile_has_no_account_dependency() {
        let base = r#"{"agy":"a","agy_sha512":"b","codex":"c","codex_sha256":"d""#;
        for tail in [
            "}",
            r#","account_sha256":"obsolete"}"#,
            r#","agy_version":"1.7.0"}"#,
            r#","agy_version":"1.7.0","account_sha256":"obsolete"}"#,
        ] {
            let parsed = parse_profile_bytes(format!("{base}{tail}").as_bytes());
            assert!(parsed.is_ok(), "tail={tail}");
        }
        assert_eq!(
            validate_profile_json(format!("{base}}}").as_bytes()).unwrap(),
            DEFAULT_VERIFIED_AGY_VERSION
        );
        assert_eq!(
            validate_profile_json(format!(r#"{base},"agy_version":"1.7.2"}}"#).as_bytes()).unwrap(),
            "1.7.2"
        );
        for tail in [
            r#","account_sha256":null,"account_sha256":null}"#,
            r#","account_sha256":{"x":1,"x":2}}"#,
            r#","pay":true}"#,
            r#","agy_version":""}"#,
            r#","agy_version":"1.7.0\n"}"#,
            r#","git":"C:\\Git\\git.exe"}"#,
        ] {
            assert!(
                parse_profile_bytes(format!("{base}{tail}").as_bytes()).is_err(),
                "should reject tail={tail}"
            );
        }
        for raw in [settings(), worktree_settings()] {
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(v["useG1Credits"], false);
            assert_eq!(v["modelProvider"], "");
            assert_eq!(v["enableTerminalSandbox"], true);
        }
    }

    #[test]
    fn live_profile_restricts_tools_and_credits() {
        let v: Value = serde_json::from_str(&settings()).unwrap();
        assert_eq!(v["useG1Credits"], false);
        assert_eq!(v["toolPermission"], "strict");
        assert_eq!(v["allowNonWorkspaceAccess"], false);
        assert_eq!(v["enableTerminalSandbox"], true);
        for tool in [
            "command",
            "read_file",
            "write_file",
            "read_url",
            "execute_url",
            "download_url",
            "mcp",
        ] {
            assert!(
                v["permissions"]["deny"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(format!("{tool}(*)")))
            );
        }
    }

    #[test]
    fn worktree_stderr_allows_benign_text_while_minimal_retains_keyword_guard() {
        let noisy = b"INFO telemetry: transient error retry suppressed; fallback unused\n";
        assert_eq!(evaluate_stderr_policy(true, noisy), Ok(noisy.len() as u64));
        assert_eq!(evaluate_stderr_policy(true, b"0 errors\n"), Ok(9));
        assert_eq!(
            evaluate_stderr_policy(false, noisy),
            Err("provider_warning")
        );
        assert_eq!(
            evaluate_stderr_policy(true, &[0xff, 0xfe]),
            Err("provider_encoding")
        );
    }

    #[test]
    fn m37c_worktree_env_reuses_sanitized_path_and_build_context_without_secrets() {
        use std::collections::BTreeMap;

        let host_env: BTreeMap<&str, &str> = BTreeMap::from([
            ("SYSTEMROOT", r"C:\Windows"),
            ("WINDIR", r"C:\Windows"),
            ("USERPROFILE", r"C:\Users\Dev"),
            ("COMSPEC", r"C:\Windows\System32\cmd.exe"),
            (
                "PATH",
                concat!(
                    r";.;.\bin;relative\tools;C:drive_rel;\\server\share;",
                    r"D:\store-base;D:\worktrees\wt1;D:\worktrees\wt1\bin;",
                    r"C:\Users\Dev\.cargo\bin;C:\Program Files\MSVC\bin;",
                    r"C:\Windows\System32;C:\Windows\system32\;",
                    r"C:\Windows\.\System32;C:\Windows\..\System32"
                ),
            ),
            ("PATHEXT", ".COM;.EXE;.BAT;.CMD;.PS1"),
            ("LIB", r"C:\Program Files\MSVC\lib"),
            ("INCLUDE", r"C:\Program Files\MSVC\include"),
            ("LIBPATH", r"C:\Program Files\MSVC\libpath"),
            ("CARGO_HOME", r"C:\Users\Dev\.cargo"),
            ("RUSTUP_HOME", r"C:\Users\Dev\.rustup"),
            ("RUSTUP_TOOLCHAIN", "1.101-x86_64-pc-windows-msvc"),
            ("CODEX_THREAD_ID", "11111111-2222-4333-8444-555555555555"),
            ("OPENAI_API_KEY", "sk-secret-openai"),
            ("GEMINI_API_KEY", "AIzaSecretGemini"),
            ("AWS_SECRET_ACCESS_KEY", "aws-secret"),
            ("GITHUB_TOKEN", "ghp_secret_token"),
        ]);

        let wt_cwd = Path::new(r"D:\worktrees\wt1");
        let proc_cwd = Path::new(r"D:\store-base");

        // WorktreeDev restores sanitized host PATH + WindowsPowerShell\v1.0 + build context without secrets.
        let wt_pairs =
            build_client_env_from_lookup(EnvProfile::WorktreeDev, wt_cwd, Some(proc_cwd), |k| {
                host_env.get(k).map(OsString::from)
            })
            .expect("worktree env");
        let wt_map: BTreeMap<&str, String> = wt_pairs
            .into_iter()
            .map(|(k, v)| (k, v.into_string().unwrap()))
            .collect();

        assert_eq!(wt_map.get("AGY_CLI_DISABLE_AUTO_UPDATE").unwrap(), "true");
        assert_eq!(
            wt_map.get("DOCKER_HOST").unwrap(),
            r"npipe:////./pipe/disabled-pairtern"
        );
        assert_eq!(wt_map.get("PATHEXT").unwrap(), ".COM;.EXE;.BAT;.CMD;.PS1");
        assert_eq!(wt_map.get("LIB").unwrap(), r"C:\Program Files\MSVC\lib");
        assert_eq!(
            wt_map.get("INCLUDE").unwrap(),
            r"C:\Program Files\MSVC\include"
        );
        assert_eq!(
            wt_map.get("LIBPATH").unwrap(),
            r"C:\Program Files\MSVC\libpath"
        );
        assert_eq!(wt_map.get("CARGO_HOME").unwrap(), r"C:\Users\Dev\.cargo");
        assert_eq!(wt_map.get("RUSTUP_HOME").unwrap(), r"C:\Users\Dev\.rustup");
        assert_eq!(
            wt_map.get("RUSTUP_TOOLCHAIN").unwrap(),
            "1.101-x86_64-pc-windows-msvc"
        );

        for forbidden in [
            "CODEX_THREAD_ID",
            "OPENAI_API_KEY",
            "GEMINI_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "GITHUB_TOKEN",
        ] {
            assert!(
                !wt_map.contains_key(forbidden),
                "secret env var {forbidden} must not pass through"
            );
        }

        let path_entries: Vec<String> = env::split_paths(wt_map.get("PATH").unwrap())
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let lower_entries: Vec<String> = path_entries
            .iter()
            .map(|p| p.trim_end_matches('\\').to_ascii_lowercase())
            .collect();
        assert!(lower_entries.contains(&r"c:\users\dev\.cargo\bin".to_string()));
        assert!(lower_entries.contains(&r"c:\program files\msvc\bin".to_string()));
        assert!(lower_entries.contains(&r"c:\windows\system32".to_string()));
        assert!(lower_entries.contains(&r"c:\windows".to_string()));
        assert!(
            lower_entries.contains(&r"c:\windows\system32\windowspowershell\v1.0".to_string()),
            "WindowsPowerShell\\v1.0 must be ensured under SystemRoot"
        );
        assert_eq!(
            lower_entries
                .iter()
                .filter(|p| p.as_str() == r"c:\windows\system32")
                .count(),
            1,
            "duplicate System32 entries must be deduplicated"
        );
        for bad in [
            "",
            ".",
            r".\bin",
            r"relative\tools",
            "c:drive_rel",
            r"\\server\share",
            r"d:\store-base",
            r"d:\worktrees\wt1",
            r"d:\worktrees\wt1\bin",
        ] {
            assert!(
                !lower_entries.contains(&bad.to_string()),
                "unsafe/cwd PATH entry '{bad}' must be excluded"
            );
        }

        // Proposal/preflight Minimal profile remains strictly minimal.
        let min_pairs =
            build_client_env_from_lookup(EnvProfile::Minimal, wt_cwd, Some(proc_cwd), |k| {
                host_env.get(k).map(OsString::from)
            })
            .expect("minimal env");
        let min_map: BTreeMap<&str, String> = min_pairs
            .into_iter()
            .map(|(k, v)| (k, v.into_string().unwrap()))
            .collect();
        assert_eq!(
            min_map.get("PATH").unwrap(),
            r"C:\Windows\System32;C:\Windows"
        );
        for worktree_only in [
            "PATHEXT",
            "LIB",
            "INCLUDE",
            "LIBPATH",
            "CARGO_HOME",
            "RUSTUP_HOME",
            "RUSTUP_TOOLCHAIN",
            "OPENAI_API_KEY",
            "CODEX_THREAD_ID",
        ] {
            assert!(
                !min_map.contains_key(worktree_only),
                "minimal profile must not include {worktree_only}"
            );
        }

        // Worktree settings preserve sandbox, request-review default, and no command allowlist.
        let wt_cfg: Value = serde_json::from_str(&worktree_settings()).unwrap();
        assert_eq!(wt_cfg["enableTerminalSandbox"], true);
        assert_eq!(wt_cfg["allowNonWorkspaceAccess"], false);
        assert_eq!(wt_cfg["disableSlashCommands"], true);
        assert!(wt_cfg.get("toolPermission").is_none());
        assert!(wt_cfg["permissions"].get("allow").is_none());
    }
}
