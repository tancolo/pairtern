//! Windows-only, explicitly provisioned, one-turn local adapter.
use super::{NativeTransport, TrustedLaunchPolicy, trusted_path};
use crate::{
    HandoffStartReport,
    development::{Job, MAX_ANSWER, MAX_PROMPT, Proposal},
    trusted::OriginBinding,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256, Sha512};
use std::{
    env,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    os::windows::{fs::OpenOptionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

type Check<T> = Result<T, &'static str>;
const MODEL: &str = "gemini-4-neon-high";
const VERSION: &str = "1.6.5";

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

struct Client<'a> {
    exe: &'a str,
    cwd: &'a Path,
    settings: String,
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
        let system = variable("SYSTEMROOT")?;
        let mut cmd = Command::new(self.exe);
        cmd.current_dir(self.cwd)
            .args(args)
            .env_clear()
            .creation_flags(0x08000000)
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
            .env("PATH", format!("{system}\\System32;{system}"))
            .env("DOCKER_HOST", r"npipe:////./pipe/disabled-pairtern")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for key in [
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
        ] {
            if let Some(v) = env::var_os(key) {
                cmd.env(key, v);
            }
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
                    .map_err(|_| "provider_timeout")?;
                let s = String::from_utf8(bytes?).map_err(|_| "provider_encoding")?;
                if kind == 0 {
                    output = s;
                } else if kind == 1 {
                    let lower = s.to_ascii_lowercase();
                    require(
                        ![
                            "denied",
                            "permission",
                            "invalid",
                            "fallback",
                            "unauthorized",
                            "billing",
                            "quota",
                            "forbidden",
                            "failed",
                            "error",
                            "timeout",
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
        if result.is_err() && child.kill().is_ok() {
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
        exe: &profile.agy,
        cwd: &work,
        settings: settings(),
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
}
