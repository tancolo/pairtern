#![cfg(windows)]
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use pairtern::monitor::{
    CLI_MAX_HISTORY_RUNS, CLI_MAX_RECENT_EVENTS, MONITOR_SNAPSHOT_SCHEMA, MonitorActor,
    MonitorAggregator, MonitorEventKind, MonitorMeta, NormalizedMonitorEvent,
};
use pairtern::monitor_launch::LaunchOutcome;
use pairtern::monitor_storage::{write_monitor_live_atomic, write_monitor_meta_once};
use pairtern::monitor_web::{
    MonitorCliMode, MonitorServerConfig, parse_monitor_args, start_monitor_web_routed_with_deps,
};
use pairtern::{
    ACK_FILE, ARTIFACT_FILE, ARTIFACTS_DIR_NAME, AckRecord, CLAIM_FILE, ClaimRecord, DELIVERY_FILE,
    DeliveryRecord, MessageId, NonEmptyText, PROTOCOL_VERSION, RESOLUTION_FILE, RUN_FILE,
    RUNS_DIR_NAME, ResolutionDecision, ResolutionRecord, RunId, RunRecord, SIMULATED_TASK_ID,
    STORE_DIR_NAME, SimulationScenario, TaskId, ThreadId, Timestamp, compute_sha256_digest,
    execute_simulated_task, fixed_task_input_digest,
};
use serde_json::Value;

const ORIGIN_UUID: &str = "11111111-2222-4333-8444-555555555555";
static SEQ: AtomicU64 = AtomicU64::new(1);

struct ScopedDir(PathBuf);

impl ScopedDir {
    fn new(label: &str) -> Self {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..512 {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("pairtern-mon-cli-{label}-{pid}-{n}"));
            if fs::create_dir(&dir).is_ok() {
                return Self(dir);
            }
        }
        panic!("failed to create temp dir");
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScopedDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn seed_sim_fixture(store: &Path, run_id_str: &str, created_at: &str, completed: bool) -> RunId {
    let run_id = RunId::new(run_id_str).unwrap();
    let run_dir = store
        .join(STORE_DIR_NAME)
        .join(RUNS_DIR_NAME)
        .join(run_id.as_str());
    fs::create_dir_all(&run_dir).unwrap();
    let ts = Timestamp::new(created_at).unwrap();
    let run = RunRecord {
        version: PROTOCOL_VERSION,
        run_id: run_id.clone(),
        task_id: TaskId::new(SIMULATED_TASK_ID).unwrap(),
        origin_thread_id: ThreadId::new(ORIGIN_UUID).unwrap(),
        input_digest: fixed_task_input_digest(),
        created_at: ts.clone(),
    };
    fs::write(
        run_dir.join(RUN_FILE),
        serde_json::to_vec_pretty(&run).unwrap(),
    )
    .unwrap();

    let msg = MessageId::new("msg-final-1").unwrap();
    let scenario = if completed {
        SimulationScenario::Correct
    } else {
        SimulationScenario::Flawed
    };
    let art = execute_simulated_task(
        scenario,
        &run.run_id,
        &run.task_id,
        &run.origin_thread_id,
        &msg,
        &run.input_digest,
        ts.clone(),
    );
    let art_dir = store
        .join(STORE_DIR_NAME)
        .join(ARTIFACTS_DIR_NAME)
        .join(run.run_id.as_str());
    fs::create_dir_all(&art_dir).unwrap();
    let mut art_bytes = serde_json::to_vec_pretty(&art).unwrap();
    art_bytes.push(b'\n');
    let payload_digest = compute_sha256_digest(&art_bytes);
    fs::write(art_dir.join(ARTIFACT_FILE), art_bytes).unwrap();

    let del = DeliveryRecord {
        version: PROTOCOL_VERSION,
        run_id: run.run_id.clone(),
        task_id: run.task_id.clone(),
        origin_thread_id: run.origin_thread_id.clone(),
        input_digest: run.input_digest.clone(),
        message_id: msg,
        outcome: art.outcome,
        payload_digest,
        delivered_at: ts.clone(),
    };
    fs::write(
        run_dir.join(DELIVERY_FILE),
        serde_json::to_vec_pretty(&del).unwrap(),
    )
    .unwrap();

    if completed {
        let claim = ClaimRecord {
            version: PROTOCOL_VERSION,
            run_id: del.run_id.clone(),
            task_id: del.task_id.clone(),
            origin_thread_id: del.origin_thread_id.clone(),
            message_id: del.message_id.clone(),
            delivery_outcome: del.outcome,
            payload_digest: del.payload_digest.clone(),
            claimed_at: ts.clone(),
        };
        fs::write(
            run_dir.join(CLAIM_FILE),
            serde_json::to_vec_pretty(&claim).unwrap(),
        )
        .unwrap();
        let res = ResolutionRecord {
            version: PROTOCOL_VERSION,
            run_id: del.run_id.clone(),
            task_id: del.task_id.clone(),
            origin_thread_id: del.origin_thread_id.clone(),
            message_id: del.message_id.clone(),
            delivery_outcome: del.outcome,
            payload_digest: del.payload_digest.clone(),
            decision: ResolutionDecision::Accepted,
            reason: NonEmptyText::new("ok").unwrap(),
            evidence: NonEmptyText::new("checked").unwrap(),
            resolved_at: ts.clone(),
        };
        fs::write(
            run_dir.join(RESOLUTION_FILE),
            serde_json::to_vec_pretty(&res).unwrap(),
        )
        .unwrap();
        let ack = AckRecord {
            version: PROTOCOL_VERSION,
            run_id: res.run_id.clone(),
            task_id: res.task_id.clone(),
            origin_thread_id: res.origin_thread_id.clone(),
            message_id: res.message_id.clone(),
            payload_digest: res.payload_digest.clone(),
            resolution_decision: res.decision,
            resolved_at: res.resolved_at.clone(),
            acknowledged_at: ts,
        };
        fs::write(
            run_dir.join(ACK_FILE),
            serde_json::to_vec_pretty(&ack).unwrap(),
        )
        .unwrap();
    }

    run_id
}

fn tree_digest_snapshot(root: &Path) -> BTreeMap<String, Option<String>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                out.insert(rel.clone(), None);
                stack.push((path, rel));
            } else if meta.is_file() {
                let bytes = fs::read(&path).unwrap();
                out.insert(rel, Some(compute_sha256_digest(&bytes).to_string()));
            }
        }
    }
    out
}

fn isolated_pairtern_cmd(cwd: &Path) -> Command {
    let sys_root = std::env::var_os("SYSTEMROOT").unwrap_or_else(|| r"C:\Windows".into());
    let win_dir = std::env::var_os("WINDIR").unwrap_or_else(|| sys_root.clone());
    let tmp = std::env::temp_dir();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pairtern"));
    cmd.current_dir(cwd)
        .env_clear()
        .env("SYSTEMROOT", sys_root)
        .env("WINDIR", win_dir)
        .env("TEMP", &tmp)
        .env("TMP", &tmp);
    cmd
}

fn run_pairtern_no_thread(cwd: &Path, args: &[&str]) -> std::process::Output {
    isolated_pairtern_cmd(cwd)
        .args(args)
        .output()
        .expect("run pairtern binary")
}

#[test]
fn p1_16_cli_without_codex_thread_id_and_store_root_matrix() {
    let fx = ScopedDir::new("p1-16");
    let empty_store = fx.path().join("empty-store");
    let other_cwd = fx.path().join("other-cwd");
    let missing_store = fx.path().join("does-not-exist");
    fs::create_dir_all(&empty_store).unwrap();
    fs::create_dir_all(&other_cwd).unwrap();

    // 1. Empty directory without CODEX_THREAD_ID -> exit 0, valid JSON, zero writes.
    let out_empty = run_pairtern_no_thread(
        &other_cwd,
        &[
            "--store-root",
            empty_store.to_str().unwrap(),
            "monitor-snapshot",
        ],
    );
    assert_eq!(out_empty.status.code(), Some(0));
    let val_empty: Value = serde_json::from_slice(&out_empty.stdout).unwrap();
    assert_eq!(val_empty["schema"], MONITOR_SNAPSHOT_SCHEMA);
    assert_eq!(val_empty["store_exists"], true);
    assert_eq!(val_empty["total_runs"], 0);
    assert_eq!(val_empty["has_inconsistent"], false);
    assert!(!empty_store.join(STORE_DIR_NAME).exists());
    assert!(!other_cwd.join(STORE_DIR_NAME).exists());

    // 2. Missing directory -> exit 0, store_exists: false, zero writes.
    let out_missing = run_pairtern_no_thread(
        &other_cwd,
        &[
            "--store-root",
            missing_store.to_str().unwrap(),
            "monitor-snapshot",
        ],
    );
    assert_eq!(out_missing.status.code(), Some(0));
    let val_missing: Value = serde_json::from_slice(&out_missing.stdout).unwrap();
    assert_eq!(val_missing["store_exists"], false);
    assert!(!missing_store.exists());

    // 3. Invalid arguments, relative paths, UNC paths -> exit 2, zero writes.
    // V2-01 migration: bare `monitor` is now a valid Local Web entry (covered in v2_01 test below);
    // all remaining invalid flags, extra args, and illegal store-root paths keep exit 2 & zero writes.
    for bad_args in [
        &["monitor-snapshot", "--unknown"][..],
        &["monitor-snapshot", "--limit", "0"][..],
        &["monitor-snapshot", "--limit", "abc"][..],
        &["monitor", "--web"][..],
        &["monitor", "--cli", "--extra"][..],
        &["monitor", "--no-open", "--extra"][..],
        &["monitor", "--no-open", "--cli"][..],
        &["--store-root", r".\relative-store", "monitor-snapshot"][..],
        &["--store-root", r"\\server\share\store", "monitor-snapshot"][..],
        &["--store-root", r"\\server\share\store", "monitor", "--cli"][..],
        &[
            "--store-root",
            r"\\server\share\store",
            "monitor",
            "--no-open",
        ][..],
    ] {
        let out = run_pairtern_no_thread(&other_cwd, bad_args);
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {bad_args:?}"
        );
    }
    assert!(!other_cwd.join(STORE_DIR_NAME).exists());

    // 4. Default directory (valid cwd without --store-root) -> exit 0, zero writes.
    let out_default = run_pairtern_no_thread(&empty_store, &["monitor-snapshot"]);
    assert_eq!(out_default.status.code(), Some(0));
    assert!(!empty_store.join(STORE_DIR_NAME).exists());

    // 5. Inconsistent run -> monitor-snapshot exits 1 (aligned with pending --json).
    let inc_store = fx.path().join("inconsistent-store");
    fs::create_dir_all(&inc_store).unwrap();
    let bad_id = seed_sim_fixture(
        &inc_store,
        "cli-inconsistent-01",
        "2026-04-01T10:00:00Z",
        false,
    );
    fs::write(
        inc_store
            .join(STORE_DIR_NAME)
            .join(RUNS_DIR_NAME)
            .join(bad_id.as_str())
            .join("unexpected.txt"),
        b"corrupt",
    )
    .unwrap();
    let out_inc = run_pairtern_no_thread(
        &other_cwd,
        &[
            "--store-root",
            inc_store.to_str().unwrap(),
            "monitor-snapshot",
        ],
    );
    assert_eq!(out_inc.status.code(), Some(1));
    let val_inc: Value = serde_json::from_slice(&out_inc.stdout).unwrap();
    assert_eq!(val_inc["has_inconsistent"], true);

    // 6. `--help` lists monitor-snapshot and monitor --cli.
    let help = run_pairtern_no_thread(&other_cwd, &["--help"]);
    assert_eq!(help.status.code(), Some(0));
    let help_text = String::from_utf8(help.stdout).unwrap();
    assert!(help_text.contains("monitor-snapshot"));
    assert!(help_text.contains("monitor --cli"));
}

#[test]
fn p1_16_junction_store_root_and_default_cwd_rejected() {
    let fx = ScopedDir::new("p1-16-junc");
    let empty_store = fx.path().join("empty-store");
    let other_cwd = fx.path().join("other-cwd");
    fs::create_dir_all(&empty_store).unwrap();
    fs::create_dir_all(&other_cwd).unwrap();

    let junc_path = fx.path().join("store-junction");
    let mk = Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            junc_path.to_str().unwrap(),
            empty_store.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(mk.success(), "mklink /J must succeed");

    let out_junc_explicit = run_pairtern_no_thread(
        &other_cwd,
        &[
            "--store-root",
            junc_path.to_str().unwrap(),
            "monitor-snapshot",
        ],
    );
    assert_eq!(out_junc_explicit.status.code(), Some(1));

    let out_junc_cli = run_pairtern_no_thread(
        &other_cwd,
        &[
            "--store-root",
            junc_path.to_str().unwrap(),
            "monitor",
            "--cli",
        ],
    );
    assert_eq!(out_junc_cli.status.code(), Some(1));

    let out_junc_default = run_pairtern_no_thread(&junc_path, &["monitor-snapshot"]);
    assert_eq!(out_junc_default.status.code(), Some(1));

    let out_junc_default_cli = run_pairtern_no_thread(&junc_path, &["monitor", "--cli"]);
    assert_eq!(out_junc_default_cli.status.code(), Some(1));
    assert!(!empty_store.join(STORE_DIR_NAME).exists());
    let _ = fs::remove_dir(&junc_path);
}

#[test]
fn p1_18_zero_writes_tree_digest_and_cli_2s_refresh_8_events_5_history_clean_exit() {
    let fx = ScopedDir::new("p1-18");
    let store = fx.path().join("store");
    let other_cwd = fx.path().join("cwd");
    fs::create_dir_all(&store).unwrap();
    fs::create_dir_all(&other_cwd).unwrap();

    // Seed 7 completed history runs (>5 so CLI must cap history at 5).
    for i in 0..7u32 {
        seed_sim_fixture(
            &store,
            &format!("hist-cli-{i:02}"),
            &format!("2026-04-01T09:00:{i:02}Z"),
            true,
        );
    }

    // Seed 1 pending run with 12 monitored live events (>8 so CLI must cap recent activity at 8).
    let pending_id = seed_sim_fixture(&store, "pending-cli-01", "2026-04-01T10:00:00Z", false);
    let start_ts = Timestamp::new("2026-04-01T10:00:00Z").unwrap();
    let meta = MonitorMeta::new(
        pending_id.clone(),
        "worktree",
        MonitorActor::sanitized("codex", "Codex", None),
        MonitorActor::sanitized("gemini", "Gemini", Some("gemini-4-neon-high")),
        Some("demo-wt".to_string()),
        Some(&["src/lib.rs".to_string()]),
        Some(300),
        start_ts.clone(),
    );
    write_monitor_meta_once(&store, &meta).unwrap();

    let mut agg = MonitorAggregator::new(pending_id.clone(), start_ts);
    for i in 1..=12u64 {
        agg.record_event(NormalizedMonitorEvent::new(
            Timestamp::new(format!("2026-04-01T10:00:{i:02}Z")).unwrap(),
            MonitorEventKind::FileRead,
            &format!("Step #{i}: read src/item_{i:02}.rs"),
            None,
        ));
    }
    write_monitor_live_atomic(&store, &agg.snapshot_live()).unwrap();

    let before_tree = tree_digest_snapshot(&store);
    let before_cwd = tree_digest_snapshot(&other_cwd);

    let snap_out = run_pairtern_no_thread(
        &other_cwd,
        &["--store-root", store.to_str().unwrap(), "monitor-snapshot"],
    );
    assert_eq!(snap_out.status.code(), Some(0));
    assert_eq!(tree_digest_snapshot(&store), before_tree);
    assert_eq!(tree_digest_snapshot(&other_cwd), before_cwd);

    // Spawn real `pairtern monitor --cli` with isolated minimal env (no CODEX_THREAD_ID); verify >=2 frames in 2.4s.
    let mut child = isolated_pairtern_cmd(&other_cwd)
        .args(["--store-root", store.to_str().unwrap(), "monitor", "--cli"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn pairtern monitor --cli");

    let mut stdout_pipe = child.stdout.take().unwrap();
    let reader_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        buf
    });

    thread::sleep(Duration::from_millis(2400));
    child.kill().expect("terminate monitor --cli cleanly");
    let _ = child.wait().expect("reap monitor --cli child");
    let output_bytes = reader_handle.join().expect("stdout reader join");
    let output_text = String::from_utf8_lossy(&output_bytes);

    let frame_count = output_text
        .matches("PairTern Monitor (read-only CLI)")
        .count();
    assert!(
        frame_count >= 2,
        "expected >=2 refresh frames in 2.4s, got {frame_count}"
    );

    let first_frame = output_text
        .split("\x1b[2J\x1b[H")
        .next()
        .unwrap_or(&output_text);
    assert!(first_frame.contains(store.to_str().unwrap()));
    assert!(first_frame.contains(pending_id.as_str()));
    assert!(first_frame.contains("Codex -> Gemini (gemini-4-neon-high)"));

    let activity_section = first_frame
        .split("Recent Activity (up to 8):")
        .nth(1)
        .unwrap()
        .split("Recent History (up to 5):")
        .next()
        .unwrap();
    let activity_lines: Vec<_> = activity_section
        .lines()
        .filter(|l| l.trim_start().starts_with("[2026-"))
        .collect();
    assert_eq!(activity_lines.len(), CLI_MAX_RECENT_EVENTS);
    assert!(!activity_section.contains("src/item_01.rs"));
    assert!(activity_section.contains("src/item_12.rs"));

    let history_section = first_frame
        .split("Recent History (up to 5):")
        .nth(1)
        .unwrap();
    let history_lines: Vec<_> = history_section
        .lines()
        .filter(|l| l.trim_start().starts_with("- "))
        .collect();
    assert_eq!(history_lines.len(), CLI_MAX_HISTORY_RUNS);

    assert_eq!(tree_digest_snapshot(&store), before_tree);
    assert_eq!(tree_digest_snapshot(&other_cwd), before_cwd);
}

#[test]
fn r2_cli_monitor_snapshot_abnormal_subdirs_zero_canary_leak_and_readonly_tree() {
    let fx = ScopedDir::new("r2-cli-canary");
    let store = fx.path().join("store");
    let other_cwd = fx.path().join("cwd");
    let runs_dir = store.join(STORE_DIR_NAME).join(RUNS_DIR_NAME);
    fs::create_dir_all(&runs_dir).unwrap();
    fs::create_dir_all(&other_cwd).unwrap();

    // Create normal control run + abnormal runs/ subdirectories with canary secrets & bad case.
    let normal_id = seed_sim_fixture(&store, "r2-normal-ctrl-01", "2026-04-01T10:00:00Z", false);
    for rogue in [
        "ghp_REVIEWCANARY123456789",
        "sk-live-secretcanary456",
        "Bearer_CANARY_999",
        "InvalidUpperCaseDir",
    ] {
        fs::create_dir_all(runs_dir.join(rogue)).unwrap();
    }

    let before_store = tree_digest_snapshot(&store);
    let before_cwd = tree_digest_snapshot(&other_cwd);

    let out = run_pairtern_no_thread(
        &other_cwd,
        &["--store-root", store.to_str().unwrap(), "monitor-snapshot"],
    );
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    let val: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(val["has_inconsistent"], true);
    assert_eq!(val["total_runs"], 5);

    let runs = val["runs"].as_array().unwrap();
    assert!(runs.iter().any(|r| r["run_id"] == normal_id.as_str()));
    assert_eq!(
        runs.iter()
            .filter(|r| r["formal_state"] == "inconsistent"
                && r["issue_count"].as_u64().unwrap_or(0) >= 1)
            .count(),
        4
    );

    for canary in [
        "ghp_REVIEWCANARY123456789",
        "REVIEWCANARY123456789",
        "sk-live-secretcanary456",
        "secretcanary456",
        "Bearer_CANARY_999",
        "CANARY_999",
        "InvalidUpperCaseDir",
    ] {
        assert!(!stdout.contains(canary), "canary '{canary}' in stdout");
        assert!(!stderr.contains(canary), "canary '{canary}' in stderr");
    }

    // Read-only invariant: directories and bytes untouched.
    assert_eq!(tree_digest_snapshot(&store), before_store);
    assert_eq!(tree_digest_snapshot(&other_cwd), before_cwd);
}

#[test]
fn r5_cli_chinese_frame_renders_without_session_env_and_exits_cleanly() {
    let fx = ScopedDir::new("r5-cli-zh");
    let store = fx.path().join("store");
    let other_cwd = fx.path().join("cwd");
    fs::create_dir_all(&store).unwrap();
    fs::create_dir_all(&other_cwd).unwrap();

    let pending_id = seed_sim_fixture(&store, "r5-cli-pending-01", "2026-04-01T10:00:00Z", false);
    let _ = seed_sim_fixture(&store, "r5-cli-done-01", "2026-04-01T09:00:00Z", true);

    let start_ts = Timestamp::new("2026-04-01T10:00:00Z").unwrap();
    let meta = MonitorMeta::new(
        pending_id.clone(),
        "worktree",
        MonitorActor::sanitized("claude", "Claude", Some("claude-opus")),
        MonitorActor::sanitized("codex_cli", "Codex CLI", Some("gpt-5")),
        Some("demo-wt".to_string()),
        Some(&["src/lib.rs".to_string()]),
        Some(180),
        start_ts,
    );
    write_monitor_meta_once(&store, &meta).unwrap();

    let mut child = isolated_pairtern_cmd(&other_cwd)
        .args(["--store-root", store.to_str().unwrap(), "monitor", "--cli"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn monitor --cli");

    let mut stdout_pipe = child.stdout.take().unwrap();
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        buf
    });
    thread::sleep(Duration::from_millis(2400));
    child.kill().expect("kill monitor --cli");
    let _ = child.wait().expect("wait monitor --cli");

    let text = String::from_utf8_lossy(&reader.join().unwrap()).into_owned();
    assert!(text.matches("PairTern Monitor (read-only CLI)").count() >= 2);
    assert!(text.contains("建档→执行→原会话复核→结束"));
    assert!(text.contains("主状态="));
    assert!(text.contains("当前责任方=编排端(Claude)"));
    assert!(text.contains("Claude (claude-opus) -> Codex CLI (gpt-5)"));
    assert!(text.contains("通知非验收"));
    assert!(text.contains("裁决已接受/已处理与合并整合分离"));
    assert!(text.contains("每 2 秒只读刷新"));
}

#[test]
fn v2_01_bare_monitor_routes_to_web_offline_stub_and_no_open_loopback_live() {
    let fx = ScopedDir::new("v2-01");
    let empty_cwd = fx.path().join("empty-cwd");
    let empty_home = fx.path().join("empty-home");
    fs::create_dir_all(&empty_cwd).unwrap();
    fs::create_dir_all(&empty_home).unwrap();

    // 1. Shared CLI router proves bare `monitor` routes to Web, `--no-open` routes to Web(no_open=true),
    //    `--cli` routes to Cli, and invalid flags are rejected.
    assert_eq!(
        parse_monitor_args(&[]),
        Ok(MonitorCliMode::Web { no_open: false })
    );
    assert_eq!(
        parse_monitor_args(&["--no-open"]),
        Ok(MonitorCliMode::Web { no_open: true })
    );
    assert_eq!(parse_monitor_args(&["--cli"]), Ok(MonitorCliMode::Cli));
    assert!(parse_monitor_args(&["--web"]).is_err());
    assert!(parse_monitor_args(&["--cli", "--extra"]).is_err());

    // 2. Offline launch stub through the exact same CLI router: proves bare `monitor` in an empty
    //    directory without CODEX_THREAD_ID and without any store serves Web HTML & empty/picker state
    //    with zero writes and without launching any real browser.
    let mut printed_url = String::new();
    let mut launched_url = String::new();
    let (handle, outcome) = start_monitor_web_routed_with_deps(
        &[],
        None,
        &empty_cwd,
        Some(empty_home.clone()),
        MonitorServerConfig::default(),
        |u| printed_url = u.to_string(),
        |u, _explicit| {
            launched_url = u.to_string();
            LaunchOutcome::EdgeApp {
                executable: PathBuf::from(r"C:\Synthetic\msedge.exe"),
            }
        },
    )
    .expect("bare monitor routes to Web");

    assert!(printed_url.starts_with("http://127.0.0.1:"));
    assert_eq!(launched_url, printed_url);
    assert!(matches!(outcome, Some(LaunchOutcome::EdgeApp { .. })));

    let port = handle.port();
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect loopback");
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream
        .write_all(
            format!(
                "GET /api/snapshot HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let resp_text = String::from_utf8(raw).unwrap();
    assert!(resp_text.starts_with("HTTP/1.1 200 OK"));
    let (_, body) = resp_text.split_once("\r\n\r\n").unwrap();
    let val: Value = serde_json::from_str(body).unwrap();
    assert_eq!(val["ok"], true);
    assert_eq!(val["selection_required"], true);
    assert!(val["snapshot"].is_null());
    assert_eq!(val["known_stores"].as_array().unwrap().len(), 0);
    assert!(!empty_cwd.join(STORE_DIR_NAME).exists());
    assert!(!empty_home.join(".pairtern-live").exists());

    handle.shutdown();
    handle.join();

    // 3. Real `pairtern monitor --no-open` child process in isolated env (no CODEX_THREAD_ID,
    //    synthetic USERPROFILE, empty cwd) binds 127.0.0.1:<port>, prints URL, serves HTTP, zero writes.
    let mut child = isolated_pairtern_cmd(&empty_cwd)
        .env("USERPROFILE", &empty_home)
        .args(["monitor", "--no-open"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn pairtern monitor --no-open");

    let stdout_pipe = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout_pipe);
    let mut url_line = String::new();
    reader
        .read_line(&mut url_line)
        .expect("read loopback URL line");
    let trimmed_url = url_line.trim();
    assert!(
        trimmed_url.starts_with("http://127.0.0.1:") && trimmed_url.ends_with('/'),
        "unexpected URL line: {trimmed_url:?}"
    );
    let live_port: u16 = trimmed_url
        .trim_start_matches("http://127.0.0.1:")
        .trim_end_matches('/')
        .parse()
        .expect("valid ephemeral port");

    let mut live_stream = TcpStream::connect(("127.0.0.1", live_port)).expect("connect live port");
    live_stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    live_stream
        .write_all(
            format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{live_port}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .unwrap();
    let mut live_raw = Vec::new();
    live_stream.read_to_end(&mut live_raw).unwrap();
    let live_text = String::from_utf8(live_raw).unwrap();
    assert!(live_text.starts_with("HTTP/1.1 200 OK"));
    assert!(live_text.contains("Cache-Control: no-store"));
    assert!(live_text.contains("X-Content-Type-Options: nosniff"));
    assert!(live_text.contains("PairTern 本地看板"));

    child.kill().expect("stop monitor --no-open");
    let _ = child.wait().expect("reap monitor --no-open");
    assert!(!empty_cwd.join(STORE_DIR_NAME).exists());
    assert!(!empty_home.join(".pairtern-live").exists());

    // 4. Junction cwd/store-root rejected for `monitor --no-open` with exit 1 and zero writes.
    let junc_path = fx.path().join("junc-web");
    let mk = Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            junc_path.to_str().unwrap(),
            empty_cwd.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(mk.success());
    let out_junc = run_pairtern_no_thread(
        &empty_cwd,
        &[
            "--store-root",
            junc_path.to_str().unwrap(),
            "monitor",
            "--no-open",
        ],
    );
    assert_eq!(out_junc.status.code(), Some(1));
    let out_junc_cwd = run_pairtern_no_thread(&junc_path, &["monitor", "--no-open"]);
    assert_eq!(out_junc_cwd.status.code(), Some(1));
    let _ = fs::remove_dir(&junc_path);
}

#[test]
fn m38c_monitor_snapshot_cli_and_help_expose_optional_task_metadata_without_altering_cli_mode() {
    let fx = ScopedDir::new("m38c-cli-snap");
    let store = fx.path().join("store");
    let other_cwd = fx.path().join("cwd");
    fs::create_dir_all(&store).unwrap();
    fs::create_dir_all(&other_cwd).unwrap();

    let run_tagged = seed_sim_fixture(&store, "m38c-cli-tagged-01", "2026-04-01T11:00:00Z", false);
    let run_plain = seed_sim_fixture(&store, "m38c-cli-plain-01", "2026-04-01T10:00:00Z", false);

    let meta_tagged = MonitorMeta::new(
        run_tagged.clone(),
        "worktree",
        MonitorActor::sanitized("codex", "Codex", None),
        MonitorActor::sanitized("gemini", "Gemini", Some("gemini-4-neon-high")),
        Some("wt-a".to_string()),
        Some(&["src/monitor.rs".to_string()]),
        Some(300),
        Timestamp::new("2026-04-01T11:00:00Z").unwrap(),
    )
    .with_task_metadata(
        Some("TASK-042-PTERN-M38C-METADATA-V1".to_string()),
        Some("补齐业务任务编号与中文标题".to_string()),
    );
    write_monitor_meta_once(&store, &meta_tagged).unwrap();

    let meta_plain = MonitorMeta::new(
        run_plain.clone(),
        "worktree",
        MonitorActor::sanitized("codex", "Codex", None),
        MonitorActor::sanitized("gemini", "Gemini", Some("gemini-4-neon-high")),
        Some("wt-b".to_string()),
        Some(&["src/monitor.rs".to_string()]),
        Some(300),
        Timestamp::new("2026-04-01T10:00:00Z").unwrap(),
    );
    write_monitor_meta_once(&store, &meta_plain).unwrap();

    let before = tree_digest_snapshot(&store);
    let out = run_pairtern_no_thread(
        &other_cwd,
        &["--store-root", store.to_str().unwrap(), "monitor-snapshot"],
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(tree_digest_snapshot(&store), before);

    let val: Value = serde_json::from_slice(&out.stdout).expect("valid monitor-snapshot JSON");
    let runs = val["runs"].as_array().unwrap();
    let j_tagged = runs
        .iter()
        .find(|r| r["run_id"] == run_tagged.as_str())
        .unwrap();
    assert_eq!(j_tagged["task_code"], "TASK-042-PTERN-M38C-METADATA-V1");
    assert_eq!(j_tagged["task_title"], "补齐业务任务编号与中文标题");

    let j_plain = runs
        .iter()
        .find(|r| r["run_id"] == run_plain.as_str())
        .unwrap();
    assert!(j_plain.get("task_code").is_none());
    assert!(j_plain.get("task_title").is_none());

    // `--help` documents optional explicit task_code and task_title for `handoff worktree`.
    let help = run_pairtern_no_thread(&other_cwd, &["--help"]);
    assert_eq!(help.status.code(), Some(0));
    let help_text = String::from_utf8(help.stdout).unwrap();
    assert!(help_text.contains("task_code"));
    assert!(help_text.contains("task_title"));
}
