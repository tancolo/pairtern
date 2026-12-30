//! Windows-only, explicitly provisioned, one-turn local adapter.
use super::{NativeTransport, TrustedLaunchPolicy, trusted_path};
use crate::{
    HandoffStartReport,
    development::{Job, MAX_ANSWER, MAX_PROMPT, Proposal},
    execution::{ExecutionError, validate_captured_stream},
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
pub(super) const MODEL: &str = "gemini-4-neon-high";
const VERSION: &str = "1.6.5";
const MIN_CAPTURE_TIMEOUT_SECS: u64 = 1;
const MAX_CAPTURE_TIMEOUT_SECS: u64 = 2700;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    agy: String,
    agy_sha512: String,
    account_sha256: String,
    codex: String,
    codex_sha256: String,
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
    json!({"useG1Credits":false,"modelProvider":"","agentMode":"","toolPermission":"strict","allowNonWorkspaceAccess":false,"enableTerminalSandbox":true,"disableSlashCommands":true,"permissions":{"deny":deny}}).to_string()
}
fn variable(key: &str) -> Check<String> {
    env::var(key).map_err(|_| "environment_missing")
}
fn check_context(home: &Path, cwd: &Path) -> Check<()> {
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
    for dir in cwd.ancestors() {
        for name in [
            "GEMINI.md",
            "AGENTS.md",
            ".agent",
            ".agents",
            ".gemini",
            "docker.exe",
        ] {
            if dir == home && matches!(name, ".gemini" | ".agents") {
                continue;
            }
            require(
                !dir.join(name).try_exists().map_err(|_| "context")?,
                "workspace_context",
            )?;
        }
    }
    Ok(())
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
fn drain(stream: impl Read, limit: u64) -> Check<Vec<u8>> {
    let mut bytes = Vec::new();
    stream
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "provider_io")?;
    require(bytes.len() as u64 <= limit, "provider_limit")?;
    Ok(bytes)
}
impl Client<'_> {
    fn call(&self, args: &[&str], input: Option<Vec<u8>>, seconds: u64) -> Check<String> {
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
        let result = (|| {
            let out = tx.clone();
            thread::Builder::new()
                .spawn(move || {
                    let _ = out.send((0, drain(stdout, 8_000_000)));
                })
                .map_err(|_| "reader")?;
            let err = tx.clone();
            thread::Builder::new()
                .spawn(move || {
                    let _ = err.send((1, drain(stderr, 256_000)));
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
            for _ in 0..3 {
                let (kind, bytes) = rx
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .map_err(|err| match err {
                        RecvTimeoutError::Timeout => "provider_timeout",
                        RecvTimeoutError::Disconnected => "provider_io",
                    })?;
                let s = String::from_utf8(bytes?).map_err(|_| "provider_encoding")?;
                if kind == 0 {
                    output = s;
                } else if kind == 1 {
                    let lower = s.to_ascii_lowercase();
                    require(
                        ![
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
                        .any(|w| lower.contains(w)),
                        "provider_warning",
                    )?;
                }
            }
            loop {
                if let Some(status) = child.try_wait().map_err(|_| "provider_io")? {
                    require(status.success(), "provider_exit")?;
                    return Ok(output);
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
    fn preflight(&self, account: &str) -> Check<()> {
        require(
            self.call(&["--version"], None, 30)?.trim() == VERSION,
            "provider_version",
        )?;
        let login = self.call(&["login", "--status"], None, 45)?;
        let email = login
            .lines()
            .find_map(|l| {
                l.trim()
                    .strip_prefix("Signed in as ")?
                    .trim_end_matches('.')
                    .strip_suffix(" (Google OAuth)")
            })
            .ok_or("oauth")?;
        require(
            format!("{:x}", Sha256::digest(email.as_bytes())) == account,
            "account",
        )?;
        require(
            self.call(&["models"], None, 45)?
                .lines()
                .any(|l| l.split_whitespace().next() == Some(MODEL)),
            "model",
        )?;
        let data = self.call(&["--settings", &self.settings, "usage", "--json"], None, 45)?;
        quota(&serde_json::from_str(&data).map_err(|_| "usage")?)
    }
    fn propose(&self, prompt: &str) -> Check<Proposal> {
        let mut bytes = serde_json::to_vec(&json!({"event":"user","message":{"content":prompt}}))
            .map_err(|_| "prompt")?;
        bytes.push(b'\n');
        let response = self.call(
            &[
                "--no-server",
                "--sandbox",
                "--disable-slash-commands",
                "--settings",
                &self.settings,
                "--model",
                MODEL,
                "--print-timeout",
                "240s",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
            ],
            Some(bytes),
            260,
        )?;
        require(
            fs::read_dir(self.cwd).is_ok_and(|mut r| r.next().is_none()),
            "workspace_changed",
        )?;
        parse(&response, self.cwd)
    }
}
fn quota(v: &Value) -> Check<()> {
    let groups = v["command"]["data"]["groups"].as_array().ok_or("usage")?;
    let mut found = groups.iter().filter(|g| g["name"] == "Gemini Models");
    let buckets = found.next().ok_or("usage")?["buckets"]
        .as_array()
        .ok_or("usage")?;
    require(
        v["status"] == "SUCCESS"
            && v["num_turns"] == 0
            && found.next().is_none()
            && buckets.len() == 2
            && ["gemini-5h", "gemini-weekly"].iter().all(|id| {
                buckets.iter().any(|b| {
                    b["id"] == *id
                        && b["remaining_fraction"]
                            .as_f64()
                            .is_some_and(|f| (0.10..=1.).contains(&f))
                })
            }),
        "quota_low_or_unknown",
    )
}
fn parse(stream: &str, cwd: &Path) -> Check<Proposal> {
    let mut session = None;
    let mut answer = None;
    for line in stream.lines() {
        let e: Value = serde_json::from_str(line).map_err(|_| "stream_invalid")?;
        require(answer.is_none(), "after_result")?;
        match e["event"].as_str() {
            Some("init") => {
                let init = &e["init"];
                let id = e["conversation_id"].as_str().ok_or("session")?;
                require(
                    session.is_none()
                        && !id.is_empty()
                        && init["model"] == MODEL
                        && init["permission_mode"] == "strict"
                        && Path::new(init["cwd"].as_str().ok_or("cwd")?) == cwd,
                    "provider_binding",
                )?;
                session = Some(id.to_owned());
            }
            Some("step_update") => {
                let step = &e["step_update"];
                require(
                    session.is_some()
                        && step
                            .get("conversation_id")
                            .is_none_or(|s| s.as_str() == session.as_deref())
                        && matches!(
                            step["step_type"].as_str(),
                            Some("user_input" | "agent_response" | "checkpoint")
                        )
                        && !matches!(
                            step["state"].as_str(),
                            Some("ERROR" | "CANCELED" | "CANCELLED")
                        )
                        && step
                            .get("tool_calls")
                            .is_none_or(|v| v.is_null() || v.as_array().is_some_and(Vec::is_empty)),
                    "unexpected_step",
                )?;
            }
            Some("result") => {
                let r = &e["result"];
                require(
                    session.is_some()
                        && r["conversation_id"].as_str() == session.as_deref()
                        && r["status"] == "SUCCESS",
                    "result_binding",
                )?;
                let text = r["response"].as_str().ok_or("empty_response")?.trim();
                require(
                    !text.is_empty() && text.len() <= MAX_ANSWER,
                    "response_size",
                )?;
                answer = Some(Proposal {
                    text: text.into(),
                    model: MODEL.into(),
                    total_tokens: r["usage"]["total_tokens"].as_u64(),
                });
            }
            _ => return Err("unexpected_event"),
        }
    }
    answer.ok_or("missing_result")
}

fn decode_hash(s: &str) -> Check<[u8; 32]> {
    require(s.len() == 64 && s.is_ascii(), "host_pin")?;
    let mut bytes = [0; 32];
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).map_err(|_| "host_pin")?;
    }
    Ok(bytes)
}

/// Only a trusted local caller supplies the process environment and private home.
fn launch(base: &Path, prompt: Option<&str>) -> Check<Option<HandoffStartReport>> {
    let raw = variable("CODEX_THREAD_ID")?;
    let binding = OriginBinding::resolve(Some(&raw)).map_err(|_| "origin_invalid")?;
    let home = PathBuf::from(variable("USERPROFILE")?);
    let root = home.join(".pairtern-live");
    let path = root.join("live.json");
    require(
        trusted_path(&path) && fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() <= 8192),
        "profile_missing",
    )?;
    let profile: Profile = serde_json::from_slice(&fs::read(path).map_err(|_| "profile")?)
        .map_err(|_| "profile_invalid")?;
    let keys = [
        "SYSTEMROOT",
        "WINDIR",
        "USERPROFILE",
        "LOCALAPPDATA",
        "APPDATA",
        "TEMP",
        "TMP",
        "USERNAME",
        "HOMEDRIVE",
        "HOMEPATH",
        "PROGRAMDATA",
        "COMSPEC",
        "PROCESSOR_ARCHITECTURE",
    ];
    let vars: Vec<_> = keys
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
    require(
        trusted_path(exe) && exe.file_name().and_then(|n| n.to_str()) == Some("agy.exe"),
        "provider_path",
    )?;
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(exe)
        .map_err(|_| "provider_unavailable")?;
    let mut digest = Sha512::new();
    io::copy(&mut file, &mut digest).map_err(|_| "provider_read")?;
    require(
        format!("{:x}", digest.finalize()) == profile.agy_sha512,
        "provider_changed",
    )?;
    let run = crate::workflow::generate_run_id("dev").map_err(|_| "run_id")?;
    let work = root.join(run.as_str());
    check_context(&home, &root)?;
    fs::create_dir(&work).map_err(|_| "worker_directory")?;
    let client = Client {
        exe,
        cwd: &work,
        settings: settings(),
        env_profile: EnvProfile::Minimal,
    };
    let result = (|| {
        client.preflight(&profile.account_sha256)?;
        let Some(prompt) = prompt else {
            return Ok(None);
        };
        let job = Job::Live {
            prompt,
            worker: Box::new(|text| client.propose(text)),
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
    require(
        !prompt.trim().is_empty() && prompt.len() <= MAX_PROMPT,
        "invalid_prompt",
    )?;
    launch(base, Some(prompt))?.ok_or("missing_delivery")
}

pub fn doctor() -> Check<()> {
    launch(Path::new("."), None).map(|_| ())
}

pub(super) fn run_with_live_profile<T>(
    extra_context_dir: Option<&Path>,
    run: &crate::RunId,
    action: impl FnOnce(
        &Path,
        &str,
        Box<
            dyn FnOnce(crate::trusted::VerifiedQueueRequest) -> crate::trusted::TransportObservation
                + '_,
        >,
    ) -> Check<T>,
) -> Check<T> {
    let home = PathBuf::from(variable("USERPROFILE")?);
    let root = home.join(".pairtern-live");
    let path = root.join("live.json");
    require(
        trusted_path(&path) && fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() <= 8192),
        "profile_missing",
    )?;
    let profile: Profile = serde_json::from_slice(&fs::read(path).map_err(|_| "profile")?)
        .map_err(|_| "profile_invalid")?;
    let keys = [
        "SYSTEMROOT",
        "WINDIR",
        "USERPROFILE",
        "LOCALAPPDATA",
        "APPDATA",
        "TEMP",
        "TMP",
        "USERNAME",
        "HOMEDRIVE",
        "HOMEPATH",
        "PROGRAMDATA",
        "COMSPEC",
        "PROCESSOR_ARCHITECTURE",
    ];
    let vars: Vec<_> = keys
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
    check_context(&home, &root)?;
    if let Some(dir) = extra_context_dir {
        check_context(&home, dir)?;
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
        client.preflight(&profile.account_sha256)
    };
    let _ = fs::remove_dir(&preflight_dir);
    preflight_result?;
    action(
        exe,
        &profile.agy_sha512,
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
    require(
        expected_sha512.len() == 128
            && expected_sha512
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid_pin",
    )?;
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
        _ => "stream_invalid",
    }
}

/// Opt-in, low-level one-turn AGY worktree capture for a trusted Windows host.
///
/// The caller supplies an already-approved absolute pinned `agy.exe` path, lowercase
/// SHA-512 digest, approved existing absolute worktree `cwd`, one bounded nonblank prompt,
/// and a timeout in `1..=2700` seconds. Returns the exact captured NDJSON stream only when
/// the child exits cleanly with no stderr anomalies and passes strict H3 stream validation.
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
    require(
        !prompt.trim().is_empty() && prompt.len() <= MAX_PROMPT,
        "invalid_prompt",
    )?;
    require(
        (MIN_CAPTURE_TIMEOUT_SECS..=MAX_CAPTURE_TIMEOUT_SECS).contains(&timeout_secs),
        "invalid_timeout",
    )?;
    require(
        is_clean_trusted_path(cwd) && fs::symlink_metadata(cwd).is_ok_and(|m| m.is_dir()),
        "workspace_path",
    )?;
    let cwd_str = cwd.to_str().ok_or("workspace_path")?;
    let _pin = verify_agy_pin(exe, sha512)?;

    let mut input = serde_json::to_vec(&json!({"event":"user","message":{"content":prompt}}))
        .map_err(|_| "prompt")?;
    input.push(b'\n');

    let client = Client {
        exe,
        cwd,
        settings: worktree_settings(),
        env_profile: EnvProfile::WorktreeDev,
    };
    let captured = client.call(
        &[
            "--no-server",
            "--sandbox",
            "--disable-slash-commands",
            "--settings",
            &client.settings,
            "--model",
            MODEL,
            "--print-timeout",
            "0",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
        ],
        Some(input),
        timeout_secs,
    )?;

    validate_captured_stream(&captured, None, MODEL, cwd_str).map_err(map_stream_error)?;
    Ok(captured)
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
}

#[cfg(test)]
mod policy_tests {
    use super::*;
    #[test]
    fn subscription_needs_both_limits() {
        let status = |second: &str, remaining: f64| json!({"status":"SUCCESS","num_turns":0,"command":{"data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-5h","remaining_fraction":0.5},{"id":second,"remaining_fraction":remaining}]}]}}});
        assert!(quota(&status("gemini-weekly", 0.1)).is_ok());
        assert!(quota(&status("gemini-weekly", 0.09)).is_err());
        assert!(quota(&status("gemini-5h", 0.8)).is_err());
        assert!(quota(&Value::Null).is_err());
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
