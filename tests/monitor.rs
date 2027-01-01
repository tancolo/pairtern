#![cfg(windows)]
#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use pairtern::development::{Proposal, Submission, TASK};
use pairtern::execution::StreamMetadataCounts;
use pairtern::git_worktree::{
    GIT_REV_PARSE_ARGS, GIT_STATUS_PORCELAIN_ARGS, GIT_WORKTREE_LIST_ARGS, GitCommandOutput,
    GitCommandRunner,
};
use pairtern::host::MockHost;
use pairtern::monitor::{
    DEFAULT_MONITOR_SNAPSHOT_LIMIT, DisplayStatus, LastPreflightError, LivenessState,
    MAX_ALLOWED_PREVIEW, MAX_EVENT_SUMMARY_BYTES, MAX_MONITOR_LIVE_BYTES, MAX_MONITOR_META_BYTES,
    MAX_RECENT_EVENTS, MONITOR_LIVE_SCHEMA, MONITOR_META_SCHEMA, MONITOR_SNAPSHOT_SCHEMA,
    MonitorActor, MonitorAggregator, MonitorEventKind, MonitorLive, MonitorMeta, MonitorStage,
    MonitorStepLifecycle, NextActor, NormalizedMonitorEvent, NotificationDisplayStatus,
    format_monitor_cli_frame, parse_rfc3339_unix_secs, query_monitor_snapshot,
    query_monitor_snapshot_at,
};
use pairtern::monitor_storage::{
    AliveLockGuard, MONITOR_ALIVE_LOCK_FILE, MONITOR_LIVE_FILE, MONITOR_META_FILE, MonitorSession,
    MonitorSessionConfig, MonitorSessionHooks, monitor_alive_lock_path, monitor_live_path,
    monitor_meta_path, monitor_run_dir, probe_alive_lock, write_last_preflight_error,
    write_monitor_live_atomic, write_monitor_meta_once,
};
use pairtern::monitor_web::{MonitorServerConfig, MonitorStoreMode, MonitorWebServer};
use pairtern::native::worktree::{
    ChangedFileSummary, WORKTREE_SUMMARY_SCHEMA_V2, WorktreeDeliverySummary,
    execute_worktree_with_git_deps, parse_worktree_request,
};
use pairtern::native::{
    MODEL, execute_proposal_monitored_with_deps, execute_proposal_monitored_with_hooks,
    parse_agy_live_event,
};
use pairtern::observation::extract_native_observation;
use pairtern::trusted::{OriginBinding, TransportObservation};
use pairtern::{
    ACK_FILE, ARTIFACT_FILE, ARTIFACTS_DIR_NAME, AckRecord, ArtifactPayload, CLAIM_FILE,
    ClaimRecord, DELIVERY_FILE, DeliveryArtifact, DeliveryOutcome, DeliveryRecord, Digest,
    HandoffStartOptions, HostContext, HostDispatchResult, INTENT_FILE, MessageId,
    NOTIFICATIONS_DIR_NAME, NonEmptyText, NotificationIntentRecord, NotificationReceiptRecord,
    NotificationReceiptStatus, PROTOCOL_VERSION, RECEIPT_FILE, RESOLUTION_FILE, RUN_FILE,
    RUNS_DIR_NAME, ResolutionDecision, ResolutionRecord, RunId, RunRecord, RunState,
    SIMULATED_TASK_ID, STORE_DIR_NAME, SafeReasonCode, SessionUuid, SimulationScenario, TaskId,
    ThreadId, Timestamp, artifact_path, compute_event_id, compute_sha256_digest,
    execute_simulated_task, fixed_task_input_digest, generate_unique_run_id, intent_path,
    notification_dir, query_status, receipt_path, run_simulation, start_handoff,
};
use serde_json::json;
use sha2::{Digest as _, Sha256, Sha512};

const ORIGIN_UUID: &str = "11111111-2222-4333-8444-555555555555";
const AGY_SESSION_UUID: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
const SAMPLE_HEAD_OID: &str = "0123456789abcdef0123456789abcdef01234567";

static SEQ: AtomicU64 = AtomicU64::new(1);

struct ScopedDir(PathBuf);

impl ScopedDir {
    fn new(label: &str) -> Self {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..512 {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("pairtern-mon-{label}-{pid}-{n}"));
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

struct Gate {
    open: Mutex<bool>,
    cv: Condvar,
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            open: Mutex::new(false),
            cv: Condvar::new(),
        })
    }

    fn open(&self) {
        let mut g = self.open.lock().unwrap();
        *g = true;
        self.cv.notify_all();
    }

    fn wait(&self) {
        let mut g = self.open.lock().unwrap();
        while !*g {
            g = self.cv.wait(g).unwrap();
        }
    }

    fn wait_timeout(&self, timeout: Duration) -> bool {
        let mut g = self.open.lock().unwrap();
        let deadline = Instant::now() + timeout;
        while !*g {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return *g;
            }
            let (next, _) = self.cv.wait_timeout(g, rem).unwrap();
            g = next;
        }
        true
    }
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if pred() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::yield_now();
        std::thread::sleep(Duration::from_millis(5));
    }
}

struct SyntheticEnvDirs {
    home: PathBuf,
    local_app: PathBuf,
    program_files: PathBuf,
    program_files_x86: PathBuf,
    path_bin: PathBuf,
    temp_dir: PathBuf,
}

fn create_synthetic_env_dirs(root: &Path) -> SyntheticEnvDirs {
    let dirs = SyntheticEnvDirs {
        home: root.join("home"),
        local_app: root.join("localappdata"),
        program_files: root.join("programfiles"),
        program_files_x86: root.join("programfiles_x86"),
        path_bin: root.join("pathbin"),
        temp_dir: root.join("tmp"),
    };
    for dir in [
        &dirs.home,
        &dirs.local_app,
        &dirs.program_files,
        &dirs.program_files_x86,
        &dirs.path_bin,
        &dirs.temp_dir,
    ] {
        fs::create_dir_all(dir).unwrap();
    }
    dirs
}

fn isolated_pairtern_command(cwd: &Path, env_dirs: &SyntheticEnvDirs) -> Command {
    let sys_root = std::env::var_os("SYSTEMROOT").unwrap_or_else(|| r"C:\Windows".into());
    let win_dir = std::env::var_os("WINDIR").unwrap_or_else(|| sys_root.clone());
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pairtern"));
    cmd.current_dir(cwd)
        .env_clear()
        .env("SYSTEMROOT", sys_root)
        .env("WINDIR", win_dir)
        .env("TEMP", &env_dirs.temp_dir)
        .env("TMP", &env_dirs.temp_dir)
        .env("USERPROFILE", &env_dirs.home)
        .env("LOCALAPPDATA", &env_dirs.local_app)
        .env("ProgramFiles", &env_dirs.program_files)
        .env("ProgramFiles(x86)", &env_dirs.program_files_x86)
        .env("PATH", &env_dirs.path_bin);
    cmd
}

fn seed_run_dir(store: &Path, run_id: &RunId) -> PathBuf {
    let dir = store
        .join(STORE_DIR_NAME)
        .join(RUNS_DIR_NAME)
        .join(run_id.as_str());
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn seed_run_record(
    store: &Path,
    run_id: &RunId,
    task_id: &str,
    input_digest: Digest,
    created_at: &str,
) -> RunRecord {
    let rec = RunRecord {
        version: PROTOCOL_VERSION,
        run_id: run_id.clone(),
        task_id: TaskId::new(task_id).unwrap(),
        origin_thread_id: ThreadId::new(ORIGIN_UUID).unwrap(),
        input_digest,
        created_at: Timestamp::new(created_at).unwrap(),
    };
    let dir = seed_run_dir(store, run_id);
    fs::write(dir.join(RUN_FILE), serde_json::to_vec_pretty(&rec).unwrap()).unwrap();
    rec
}

fn seed_artifact_file(store: &Path, artifact: &DeliveryArtifact) -> Digest {
    let dir = store
        .join(STORE_DIR_NAME)
        .join(ARTIFACTS_DIR_NAME)
        .join(artifact.run_id.as_str());
    fs::create_dir_all(&dir).unwrap();
    let mut bytes = serde_json::to_vec_pretty(artifact).unwrap();
    bytes.push(b'\n');
    let digest = compute_sha256_digest(&bytes);
    fs::write(dir.join(ARTIFACT_FILE), bytes).unwrap();
    digest
}

fn seed_delivery_record(
    store: &Path,
    run: &RunRecord,
    outcome: DeliveryOutcome,
    payload_digest: Digest,
    delivered_at: &str,
) -> DeliveryRecord {
    let rec = DeliveryRecord {
        version: PROTOCOL_VERSION,
        run_id: run.run_id.clone(),
        task_id: run.task_id.clone(),
        origin_thread_id: run.origin_thread_id.clone(),
        input_digest: run.input_digest.clone(),
        message_id: MessageId::new("msg-final-1").unwrap(),
        outcome,
        payload_digest,
        delivered_at: Timestamp::new(delivered_at).unwrap(),
    };
    let dir = seed_run_dir(store, &run.run_id);
    fs::write(
        dir.join(DELIVERY_FILE),
        serde_json::to_vec_pretty(&rec).unwrap(),
    )
    .unwrap();
    rec
}

fn seed_claim_record(store: &Path, delivery: &DeliveryRecord, claimed_at: &str) -> ClaimRecord {
    let rec = ClaimRecord {
        version: PROTOCOL_VERSION,
        run_id: delivery.run_id.clone(),
        task_id: delivery.task_id.clone(),
        origin_thread_id: delivery.origin_thread_id.clone(),
        message_id: delivery.message_id.clone(),
        delivery_outcome: delivery.outcome,
        payload_digest: delivery.payload_digest.clone(),
        claimed_at: Timestamp::new(claimed_at).unwrap(),
    };
    let dir = seed_run_dir(store, &delivery.run_id);
    fs::write(
        dir.join(CLAIM_FILE),
        serde_json::to_vec_pretty(&rec).unwrap(),
    )
    .unwrap();
    rec
}

fn seed_resolution_record(
    store: &Path,
    delivery: &DeliveryRecord,
    decision: ResolutionDecision,
    reason: &str,
    evidence: &str,
    resolved_at: &str,
) -> ResolutionRecord {
    let rec = ResolutionRecord {
        version: PROTOCOL_VERSION,
        run_id: delivery.run_id.clone(),
        task_id: delivery.task_id.clone(),
        origin_thread_id: delivery.origin_thread_id.clone(),
        message_id: delivery.message_id.clone(),
        delivery_outcome: delivery.outcome,
        payload_digest: delivery.payload_digest.clone(),
        decision,
        reason: NonEmptyText::new(reason).unwrap(),
        evidence: NonEmptyText::new(evidence).unwrap(),
        resolved_at: Timestamp::new(resolved_at).unwrap(),
    };
    let dir = seed_run_dir(store, &delivery.run_id);
    fs::write(
        dir.join(RESOLUTION_FILE),
        serde_json::to_vec_pretty(&rec).unwrap(),
    )
    .unwrap();
    rec
}

fn seed_ack_record(store: &Path, resolution: &ResolutionRecord, ack_at: &str) -> AckRecord {
    let rec = AckRecord {
        version: PROTOCOL_VERSION,
        run_id: resolution.run_id.clone(),
        task_id: resolution.task_id.clone(),
        origin_thread_id: resolution.origin_thread_id.clone(),
        message_id: resolution.message_id.clone(),
        payload_digest: resolution.payload_digest.clone(),
        resolution_decision: resolution.decision,
        resolved_at: resolution.resolved_at.clone(),
        acknowledged_at: Timestamp::new(ack_at).unwrap(),
    };
    let dir = seed_run_dir(store, &resolution.run_id);
    fs::write(dir.join(ACK_FILE), serde_json::to_vec_pretty(&rec).unwrap()).unwrap();
    rec
}

fn seed_sim_run_stage(
    store: &Path,
    run_id_str: &str,
    scenario: SimulationScenario,
    created_at: &str,
    stage: &str,
) -> (RunRecord, Option<DeliveryRecord>) {
    let run_id = RunId::new(run_id_str).unwrap();
    let run = seed_run_record(
        store,
        &run_id,
        SIMULATED_TASK_ID,
        fixed_task_input_digest(),
        created_at,
    );
    if stage == "created" {
        return (run, None);
    }
    let msg = MessageId::new("msg-final-1").unwrap();
    let art = execute_simulated_task(
        scenario,
        &run.run_id,
        &run.task_id,
        &run.origin_thread_id,
        &msg,
        &run.input_digest,
        Timestamp::new(created_at).unwrap(),
    );
    let digest = seed_artifact_file(store, &art);
    let del = seed_delivery_record(store, &run, art.outcome, digest, created_at);
    if stage == "delivered" {
        return (run, Some(del));
    }
    let _claim = seed_claim_record(store, &del, created_at);
    if stage == "claimed" {
        return (run, Some(del));
    }
    let decision = match scenario {
        SimulationScenario::Correct => ResolutionDecision::Accepted,
        SimulationScenario::Flawed => ResolutionDecision::Rejected,
        SimulationScenario::Failure => ResolutionDecision::FailureExplained,
    };
    let res = seed_resolution_record(
        store,
        &del,
        decision,
        "independent check",
        "verified evidence",
        created_at,
    );
    if stage == "resolved" {
        return (run, Some(del));
    }
    let _ack = seed_ack_record(store, &res, created_at);
    (run, Some(del))
}

struct MockGitRunner {
    rev_parse: Vec<u8>,
    wt_list: Vec<u8>,
    status: Arc<Mutex<Vec<u8>>>,
}

impl GitCommandRunner for MockGitRunner {
    fn run_readonly(&self, _wt: &Path, args: &[&str]) -> Result<GitCommandOutput, &'static str> {
        if args == GIT_REV_PARSE_ARGS {
            Ok(GitCommandOutput {
                exit_code: 0,
                stdout: self.rev_parse.clone(),
                stderr_len: 0,
            })
        } else if args == GIT_WORKTREE_LIST_ARGS {
            Ok(GitCommandOutput {
                exit_code: 0,
                stdout: self.wt_list.clone(),
                stderr_len: 0,
            })
        } else if args == GIT_STATUS_PORCELAIN_ARGS {
            Ok(GitCommandOutput {
                exit_code: 0,
                stdout: self.status.lock().unwrap().clone(),
                stderr_len: 0,
            })
        } else {
            Err("unexpected_git_subcommand")
        }
    }
}

fn setup_linked_worktree_fixture(
    label: &str,
) -> (
    ScopedDir,
    PathBuf,
    PathBuf,
    MockGitRunner,
    Arc<Mutex<Vec<u8>>>,
) {
    let root = ScopedDir::new(label);
    let store = root.path().join("store");
    let main_wt = root.path().join("main-repo");
    let common = main_wt.join(".git");
    let gitdir = common.join("worktrees").join("wt1");
    let wt = root.path().join("linked-proj");

    fs::create_dir_all(&store).unwrap();
    fs::create_dir_all(common.join("info")).unwrap();
    fs::create_dir_all(&gitdir).unwrap();
    fs::create_dir_all(wt.join("src")).unwrap();

    fs::write(
        wt.join(".git"),
        format!("gitdir: {}\n", gitdir.to_str().unwrap().replace('\\', "/")),
    )
    .unwrap();
    fs::write(
        gitdir.join("gitdir"),
        format!("{}\n", wt.join(".git").to_str().unwrap().replace('\\', "/")),
    )
    .unwrap();
    fs::write(gitdir.join("commondir"), "../..\n").unwrap();
    fs::write(gitdir.join("HEAD"), format!("{SAMPLE_HEAD_OID}\n")).unwrap();
    fs::write(common.join("info").join("exclude"), "# exclude\n").unwrap();
    fs::write(wt.join("src").join("lib.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();

    let rev = format!(
        "{}\n{}\n{}\ntrue\nfalse\n{SAMPLE_HEAD_OID}\n",
        wt.display(),
        gitdir.display(),
        common.display()
    )
    .into_bytes();
    let list = format!(
        "worktree {}\nHEAD {SAMPLE_HEAD_OID}\nbranch refs/heads/main\n\nworktree {}\nHEAD {SAMPLE_HEAD_OID}\nbranch refs/heads/wt1\n",
        main_wt.display(),
        wt.display()
    )
    .into_bytes();
    let status = Arc::new(Mutex::new(Vec::new()));
    let runner = MockGitRunner {
        rev_parse: rev,
        wt_list: list,
        status: Arc::clone(&status),
    };
    (root, store, wt, runner, status)
}

fn canonical_run_files(store: &Path, run_id: &RunId) -> BTreeSet<String> {
    let dir = store
        .join(STORE_DIR_NAME)
        .join(RUNS_DIR_NAME)
        .join(run_id.as_str());
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

fn valid_worktree_ndjson(cwd: &Path) -> String {
    format!(
        "{}\n{}\n{}\n{}\n",
        json!({
            "event": "init",
            "conversation_id": AGY_SESSION_UUID,
            "init": {
                "model": MODEL,
                "permission_mode": "request-review",
                "cwd": cwd.to_str().unwrap()
            }
        }),
        json!({
            "event": "step_update",
            "conversation_id": AGY_SESSION_UUID,
            "step_update": {
                "conversation_id": AGY_SESSION_UUID,
                "step_index": 1,
                "step_type": "tool",
                "state": "ACTIVE",
                "tool_name": "write_file",
                "call_id": "call-1",
                "tool_info": { "name": "write_file", "parameters": { "Path": "src/lib.rs" } }
            }
        }),
        json!({
            "event": "step_update",
            "conversation_id": AGY_SESSION_UUID,
            "step_update": {
                "conversation_id": AGY_SESSION_UUID,
                "step_index": 1,
                "step_type": "tool",
                "state": "DONE",
                "tool_name": "write_file",
                "call_id": "call-1",
                "tool_info": { "name": "write_file", "parameters": { "Path": "src/lib.rs" } }
            }
        }),
        json!({
            "event": "result",
            "conversation_id": AGY_SESSION_UUID,
            "result": {
                "conversation_id": AGY_SESSION_UUID,
                "status": "SUCCESS",
                "response": "Updated lib.rs",
                "finished_reason": "stop"
            }
        })
    )
}

#[test]
fn p1_01_worktree_develop_bundle_simulation_doctor_and_formal_runs_purity() {
    let (_fx, store, wt, runner, status_ref) = setup_linked_worktree_fixture("p1-01");
    let origin = OriginBinding::resolve(Some(ORIGIN_UUID)).unwrap();

    // 1. Worktree run
    let req = parse_worktree_request(
        json!({
            "worktree": wt.to_str().unwrap(),
            "prompt": "Update lib.rs safely",
            "allowed": ["src/lib.rs"],
            "timeout_secs": 120
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    let run_wt = generate_unique_run_id().unwrap();
    let st_clone = Arc::clone(&status_ref);
    let wt_meta_path = monitor_meta_path(&store, &run_wt);
    let wt_report = execute_worktree_with_git_deps(
        &store,
        &origin,
        run_wt.clone(),
        &req,
        MODEL,
        &runner,
        move |cwd, _, _| {
            assert!(
                wait_until(Duration::from_secs(3), || wt_meta_path.is_file()),
                "detached monitor worker should initialize meta.json while worktree worker runs"
            );
            fs::write(cwd.join("src").join("lib.rs"), "pub fn v() -> u32 { 2 }\n").unwrap();
            *st_clone.lock().unwrap() = b" M src/lib.rs\0".to_vec();
            Ok((valid_worktree_ndjson(cwd), 0))
        },
        |_| TransportObservation::CleanExit,
    )
    .unwrap();
    assert_eq!(wt_report.delivery_outcome, DeliveryOutcome::Success);

    // 2. Develop run (pure proposal, no worktree fields)
    let run_dev = generate_unique_run_id().unwrap();
    let dev_meta_path = monitor_meta_path(&store, &run_dev);
    execute_proposal_monitored_with_deps(
        &store,
        &origin,
        run_dev.clone(),
        "develop",
        "Design a safe helper",
        MonitorActor::sanitized("codex", "Codex", None),
        MonitorActor::sanitized("gemini", "Gemini", Some(MODEL)),
        move |_prompt, sink| {
            assert!(
                wait_until(Duration::from_secs(3), || dev_meta_path.is_file()),
                "detached monitor worker should initialize meta.json while develop worker runs"
            );
            if let Some(s) = sink {
                s.try_send_line(
                    json!({"event":"init","conversation_id":AGY_SESSION_UUID,"init":{}})
                        .to_string()
                        .into_bytes(),
                );
            }
            Ok(Proposal {
                text: "Proposed helper design".into(),
                model: MODEL.into(),
                total_tokens: Some(42),
            })
        },
        |_| TransportObservation::CleanExit,
    )
    .unwrap();

    // 3. Bundle run (distinguished mode = bundle, no worktree fields)
    let run_bundle = generate_unique_run_id().unwrap();
    let bundle_meta_path = monitor_meta_path(&store, &run_bundle);
    execute_proposal_monitored_with_deps(
        &store,
        &origin,
        run_bundle.clone(),
        "bundle",
        "Review bundle excerpt",
        MonitorActor::sanitized("codex", "Codex", None),
        MonitorActor::sanitized("gemini", "Gemini", Some(MODEL)),
        move |_prompt, _sink| {
            assert!(
                wait_until(Duration::from_secs(3), || bundle_meta_path.is_file()),
                "detached monitor worker should initialize meta.json while bundle worker runs"
            );
            Ok(Proposal {
                text: r#"{"edits":[]}"#.into(),
                model: MODEL.into(),
                total_tokens: Some(12),
            })
        },
        |_| TransportObservation::CleanExit,
    )
    .unwrap();

    // 4. Simulation run (no monitor sidecar, no fabricated live activity)
    let sim = run_simulation(&store, SimulationScenario::Correct, None).unwrap();
    assert!(
        !monitor_run_dir(&store, &sim.run_id).exists(),
        "simulation must not create monitor sidecar"
    );

    // 5. doctor --print-profile creates zero store files in an empty dir under strict env isolation
    let empty_dir = ScopedDir::new("p1-01-doctor");
    let doctor_env_root = ScopedDir::new("p1-01-doctor-env");
    let env_dirs = create_synthetic_env_dirs(doctor_env_root.path());
    let doc = isolated_pairtern_command(empty_dir.path(), &env_dirs)
        .args(["handoff", "doctor", "--print-profile"])
        .output()
        .unwrap();
    assert_eq!(doc.status.code(), Some(0));
    assert!(!empty_dir.path().join(STORE_DIR_NAME).exists());

    // Formal runs/<run_id> contains ONLY canonical protocol files (zero monitor files).
    let canonical = BTreeSet::from([
        RUN_FILE.to_string(),
        DELIVERY_FILE.to_string(),
        CLAIM_FILE.to_string(),
        RESOLUTION_FILE.to_string(),
        ACK_FILE.to_string(),
    ]);
    for id in [&run_wt, &run_dev, &run_bundle, &sim.run_id] {
        let files = canonical_run_files(&store, id);
        assert!(
            files.is_subset(&canonical),
            "unexpected files in runs/{id}: {files:?}"
        );
        assert!(
            wait_until(Duration::from_secs(3), || {
                !monitor_alive_lock_path(&store, id).exists()
            }),
            "alive.lock must be cleaned after finish for {id}"
        );
    }

    let snap = query_monitor_snapshot(&store, DEFAULT_MONITOR_SNAPSHOT_LIMIT).unwrap();
    assert_eq!(snap.schema, MONITOR_SNAPSHOT_SCHEMA);
    assert!(!snap.has_inconsistent);
    assert_eq!(snap.total_runs, 4);

    let find = |id: &RunId| snap.runs.iter().find(|r| r.run_id == id.as_str()).unwrap();
    let v_wt = find(&run_wt);
    assert_eq!(v_wt.mode, "worktree");
    assert_eq!(v_wt.source, "monitored");
    assert_eq!(v_wt.workspace_label.as_deref(), Some("linked-proj"));
    assert_eq!(v_wt.allowed_count, Some(1));
    assert_eq!(v_wt.allowed_preview, vec!["src/lib.rs"]);
    assert_eq!(
        v_wt.delivery_summary
            .as_ref()
            .and_then(|d| d.changed_file_count),
        Some(1)
    );

    let v_dev = find(&run_dev);
    assert_eq!(v_dev.mode, "develop");
    assert_eq!(v_dev.source, "monitored");
    assert!(v_dev.workspace_label.is_none());
    assert!(v_dev.allowed_count.is_none());
    assert!(v_dev.allowed_preview.is_empty());

    let v_bundle = find(&run_bundle);
    assert_eq!(v_bundle.mode, "bundle");
    assert_eq!(v_bundle.source, "monitored");
    assert!(v_bundle.workspace_label.is_none());
    assert!(v_bundle.allowed_count.is_none());

    let v_sim = find(&sim.run_id);
    assert_eq!(v_sim.source, "simulation");
    assert_eq!(v_sim.mode, "simulation");
    assert!(v_sim.recent_events.is_empty());
    assert_eq!(v_sim.observed_steps, 0);
}

#[test]
fn p1_02_meta_bounds_neutrality_preview_limit_case_cross_run() {
    let dir = ScopedDir::new("p1-02");
    let store = dir.path();

    let run1 = RunId::new("run-meta-01").unwrap();
    let run2 = RunId::new("run-meta-02").unwrap();
    let digest =
        Digest::new("sha256:0000000000000000000000000000000000000000000000000000000000000000")
            .unwrap();
    seed_run_record(store, &run1, TASK, digest.clone(), "2026-04-01T10:00:00Z");
    seed_run_record(store, &run2, TASK, digest, "2026-04-01T10:00:00Z");

    // 12 allowed paths -> preview strictly capped at 8 while allowed_count = 12.
    let allowed: Vec<String> = (0..12).map(|i| format!("src/file_{i:02}.rs")).collect();
    let meta = MonitorMeta::new(
        run1.clone(),
        "worktree",
        MonitorActor::sanitized("claude", "Claude", None),
        MonitorActor::sanitized("codex_cli", "Codex CLI", Some("codex-5")),
        Some("safe-repo".to_string()),
        Some(&allowed),
        Some(600),
        Timestamp::new("2026-04-01T10:00:00Z").unwrap(),
    );
    assert_eq!(meta.schema, MONITOR_META_SCHEMA);
    assert_eq!(meta.allowed_count, Some(12));
    assert_eq!(meta.allowed_preview.len(), MAX_ALLOWED_PREVIEW);
    write_monitor_meta_once(store, &meta).unwrap();
    let meta_bytes = fs::read(monitor_meta_path(store, &run1)).unwrap();
    assert!(meta_bytes.len() as u64 <= MAX_MONITOR_META_BYTES);

    // Cross-run meta.json inside run2 claiming run1 must be rejected (degraded, formal unaffected).
    let run2_mon = monitor_run_dir(store, &run2);
    fs::create_dir_all(&run2_mon).unwrap();
    fs::write(run2_mon.join(MONITOR_META_FILE), &meta_bytes).unwrap();
    let snap = query_monitor_snapshot(store, 50).unwrap();
    assert!(!snap.has_inconsistent);
    let r2 = snap
        .runs
        .iter()
        .find(|r| r.run_id == "run-meta-02")
        .unwrap();
    assert!(r2.sidecar_degraded);
    assert!(r2.orchestrator.is_none());
    assert_eq!(r2.formal_state, "created");

    // Case alias META.JSON rejected safely without making formal status inconsistent.
    fs::remove_file(run2_mon.join(MONITOR_META_FILE)).unwrap();
    fs::write(run2_mon.join("META.JSON"), &meta_bytes).unwrap();
    let snap_case = query_monitor_snapshot(store, 50).unwrap();
    assert!(!snap_case.has_inconsistent);
    let r2_case = snap_case
        .runs
        .iter()
        .find(|r| r.run_id == "run-meta-02")
        .unwrap();
    assert!(r2_case.sidecar_degraded);
    assert!(r2_case.orchestrator.is_none());
}

#[test]
fn p1_02_junction_sidecar_degrades_safely() {
    let dir = ScopedDir::new("p1-02-junc");
    let store = dir.path();
    let run3 = RunId::new("run-meta-03").unwrap();
    let digest =
        Digest::new("sha256:0000000000000000000000000000000000000000000000000000000000000000")
            .unwrap();
    seed_run_record(store, &run3, TASK, digest, "2026-04-01T10:00:00Z");

    let outside = ScopedDir::new("p1-02-target");
    let mon_parent = store.join(STORE_DIR_NAME).join("monitor");
    fs::create_dir_all(&mon_parent).unwrap();
    let run3_mon = monitor_run_dir(store, &run3);
    let status = Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            run3_mon.to_str().unwrap(),
            outside.path().to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(status.success(), "mklink /J should succeed on Windows");

    let snap_junc = query_monitor_snapshot(store, 50).unwrap();
    assert!(!snap_junc.has_inconsistent);
    let r3 = snap_junc
        .runs
        .iter()
        .find(|r| r.run_id == "run-meta-03")
        .unwrap();
    assert!(r3.sidecar_degraded);
    assert_eq!(r3.liveness, LivenessState::Unknown);
    assert_eq!(r3.formal_state, "created");
    let _ = fs::remove_dir(&run3_mon);
}

#[test]
fn p1_03_live_bounds_utf8_throttle_atomic_replace_dedup_dropped() {
    let dir = ScopedDir::new("p1-03");
    let store = dir.path();
    let run_id = RunId::new("run-live-03").unwrap();
    let start_ts = Timestamp::new("2026-04-01T10:00:00Z").unwrap();

    // 1. Aggregator UTF-8 boundary (<= 120 bytes), 15-event ring buffer, dedup, <16384 bytes.
    let mut agg = MonitorAggregator::new(run_id.clone(), start_ts.clone());
    agg.advance_stage(MonitorStage::Executing, start_ts.clone());

    let long_utf8 = "中文测试内容🚀".repeat(20);
    agg.record_event(NormalizedMonitorEvent::new(
        start_ts.clone(),
        MonitorEventKind::Agent,
        &long_utf8,
        None,
    ));
    let live_utf8 = agg.snapshot_live();
    let ev = live_utf8.recent_events.last().unwrap();
    assert!(ev.summary.len() <= MAX_EVENT_SUMMARY_BYTES);
    assert!(std::str::from_utf8(ev.summary.as_bytes()).is_ok());

    // ACTIVE + DONE for step #7 merge into 1 step and 1 event entry via structured step_id/lifecycle.
    agg.record_event(NormalizedMonitorEvent::with_step(
        start_ts.clone(),
        MonitorEventKind::Command,
        "Step #7: running command",
        None,
        Some("7".to_string()),
        Some(MonitorStepLifecycle::Active),
    ));
    assert_eq!(agg.snapshot_live().observed_steps, 1);
    assert!(agg.snapshot_live().active_step.is_some());
    agg.record_event(NormalizedMonitorEvent::with_step(
        Timestamp::new("2026-04-01T10:00:02Z").unwrap(),
        MonitorEventKind::Command,
        "Step #7: command finished (exit 0)",
        Some(0),
        Some("7".to_string()),
        Some(MonitorStepLifecycle::Done),
    ));
    let after_done = agg.snapshot_live();
    assert_eq!(after_done.observed_steps, 1);
    assert!(after_done.active_step.is_none());
    let step7_events: Vec<_> = after_done
        .recent_events
        .iter()
        .filter(|e| e.step_id.as_deref() == Some("7"))
        .collect();
    assert_eq!(step7_events.len(), 1);
    assert_eq!(step7_events[0].exit_code, Some(0));

    for i in 10..35u64 {
        agg.record_event(NormalizedMonitorEvent::with_step(
            Timestamp::new("2026-04-01T10:00:03Z").unwrap(),
            MonitorEventKind::FileRead,
            &format!("Step #{i}: read src/mod_{i}.rs"),
            None,
            Some(i.to_string()),
            Some(MonitorStepLifecycle::Done),
        ));
    }
    agg.set_dropped_events(4);
    let final_live = agg.snapshot_live();
    assert_eq!(final_live.schema, MONITOR_LIVE_SCHEMA);
    assert!(final_live.untrusted_provisional);
    assert_eq!(final_live.recent_events.len(), MAX_RECENT_EVENTS);
    assert!(final_live.truncated_events >= 10);
    assert_eq!(final_live.dropped_events, 4);
    let json_bytes = serde_json::to_vec(&final_live).unwrap();
    assert!(json_bytes.len() as u64 <= MAX_MONITOR_LIVE_BYTES);

    // 2. Atomic replace skips on rename conflict and preserves old live.json intact.
    write_monitor_live_atomic(store, &final_live).unwrap();
    let live_path = monitor_live_path(store, &run_id);
    let before_bytes = fs::read(&live_path).unwrap();

    let conflict_handle = OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(&live_path)
        .unwrap();
    let mut updated_live = final_live.clone();
    updated_live.stage = MonitorStage::RecordingDelivery;
    let conflict_res = write_monitor_live_atomic(store, &updated_live);
    assert!(conflict_res.is_err(), "rename conflict must be skipped");
    drop(conflict_handle);

    assert_eq!(fs::read(&live_path).unwrap(), before_bytes);
    let leftover_tmps: Vec<_> = fs::read_dir(monitor_run_dir(store, &run_id))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".pairtern-mon-tmp-"))
        .collect();
    assert!(leftover_tmps.is_empty());

    // 3. Throttle >= 1s for normal events vs immediate stage change.
    let published = Arc::new(Mutex::new(Vec::<MonitorLive>::new()));
    let pub_clone = Arc::clone(&published);
    let active_gate = Gate::new();
    let active_open = Arc::clone(&active_gate);
    let meta = MonitorMeta::new(
        RunId::new("run-throttle-03").unwrap(),
        "develop",
        MonitorActor::sanitized("codex", "Codex", None),
        MonitorActor::sanitized("gemini", "Gemini", None),
        None,
        None,
        Some(60),
        start_ts.clone(),
    );
    let mut sess = MonitorSession::start_with_hooks(
        store,
        meta,
        MonitorSessionConfig {
            queue_capacity: 32,
            throttle_interval: Duration::from_secs(1),
            publisher: Some(Box::new(move |live| {
                pub_clone.lock().unwrap().push(live.clone());
                Ok(())
            })),
            line_parser: Some(parse_agy_live_event),
        },
        MonitorSessionHooks {
            on_active: Some(Box::new(move || active_open.open())),
            ..MonitorSessionHooks::default()
        },
    )
    .unwrap();
    let done = sess.completion_handle();
    assert!(active_gate.wait_timeout(Duration::from_secs(5)));
    sess.advance_stage(MonitorStage::Executing);
    let sink = sess.sink();
    for i in 0..10 {
        sink.try_send_event(NormalizedMonitorEvent::with_step(
            start_ts.clone(),
            MonitorEventKind::FileRead,
            &format!("Step #{i}: read src/a.rs"),
            None,
            Some(i.to_string()),
            Some(MonitorStepLifecycle::Done),
        ));
    }
    std::thread::sleep(Duration::from_millis(120));
    let count_before_1s = published.lock().unwrap().len();
    assert!(
        count_before_1s <= 3,
        "normal events must be throttled >= 1s, saw {count_before_1s} writes"
    );
    sess.finish(MonitorStage::FinishedSuccess);
    assert!(done.wait_timeout(Duration::from_secs(5)));
    assert!(
        published
            .lock()
            .unwrap()
            .last()
            .is_some_and(|l| l.stage == MonitorStage::FinishedSuccess)
    );
}

#[test]
fn p1_08_windows_alive_lock_subprocess_kill_normal_exit_missing_race() {
    let dir = ScopedDir::new("p1-08");
    let store = dir.path();
    let run_id = RunId::new("run-lock-08").unwrap();
    let ts_str = "2026-04-01T10:00:00Z";
    let ts = Timestamp::new(ts_str).unwrap();
    let digest =
        Digest::new("sha256:0000000000000000000000000000000000000000000000000000000000000000")
            .unwrap();

    let run = seed_run_record(store, &run_id, TASK, digest.clone(), ts_str);

    // Case 1: Creation race / missing alive.lock -> NotObserved -> CreatedUnknown (NOT interrupted).
    assert_eq!(probe_alive_lock(store, &run_id), LivenessState::NotObserved);
    let snap_missing = query_monitor_snapshot(store, 50).unwrap();
    assert_eq!(
        snap_missing.runs[0].display_status,
        DisplayStatus::CreatedUnknown
    );

    let mut live = MonitorLive::initial(run_id.clone(), ts.clone());
    live.stage = MonitorStage::Executing;
    write_monitor_live_atomic(store, &live).unwrap();
    let lock_path = monitor_alive_lock_path(store, &run_id);

    // Case 2: Real Windows subprocess holds alive.lock with FileShare.None (share_mode 0).
    let ps_script = format!(
        "$p = '{}'; $f = [System.IO.File]::Open($p, [System.IO.FileMode]::OpenOrCreate, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::None); [Console]::Out.WriteLine('LOCKED'); [Console]::Out.Flush(); Start-Sleep -Seconds 30; $f.Close()",
        lock_path.to_str().unwrap().replace('\'', "''")
    );
    let mut child = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps_script])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn powershell lock holder");
    let mut line = String::new();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    reader.read_line(&mut line).expect("read LOCKED line");
    assert_eq!(line.trim(), "LOCKED");

    assert_eq!(probe_alive_lock(store, &run_id), LivenessState::LockHeld);
    let snap_held = query_monitor_snapshot_at(
        store,
        50,
        parse_rfc3339_unix_secs("2026-04-01T10:00:10Z").unwrap() as u64,
    )
    .unwrap();
    assert_eq!(snap_held.runs[0].display_status, DisplayStatus::Running);
    assert_eq!(snap_held.runs[0].liveness, LivenessState::LockHeld);

    // Case 3: Force kill child -> OS releases lock, stale alive.lock remains, formal still Created -> Interrupted!
    child.kill().expect("kill lock holder");
    let _ = child.wait();
    assert!(
        lock_path.is_file(),
        "stale alive.lock should remain after hard kill"
    );
    assert_eq!(probe_alive_lock(store, &run_id), LivenessState::StaleLock);
    let snap_killed = query_monitor_snapshot(store, 50).unwrap();
    assert_eq!(
        snap_killed.runs[0].display_status,
        DisplayStatus::Interrupted
    );
    assert!(
        snap_killed.runs[0]
            .status_note
            .to_ascii_lowercase()
            .contains("original session")
    );
    assert!(
        snap_killed.runs[0]
            .status_note
            .to_ascii_lowercase()
            .contains("do not auto-redispatch")
    );

    // Case 4: Delivery race — once formal delivery.json is recorded, stale alive.lock NEVER causes Interrupted!
    seed_delivery_record(
        store,
        &run,
        DeliveryOutcome::Success,
        Digest::new("sha256:1111111111111111111111111111111111111111111111111111111111111111")
            .unwrap(),
        "2026-04-01T10:01:00Z",
    );
    let snap_delivered = query_monitor_snapshot(store, 50).unwrap();
    assert_eq!(
        snap_delivered.runs[0].display_status,
        DisplayStatus::AwaitingReview
    );

    // Case 5: Normal AliveLockGuard drop cleans up its own alive.lock cleanly.
    let run2 = RunId::new("run-lock-normal").unwrap();
    seed_run_record(store, &run2, TASK, digest, ts_str);
    {
        let guard = AliveLockGuard::acquire(store, &run2).unwrap();
        assert_eq!(probe_alive_lock(store, &run2), LivenessState::LockHeld);
        assert!(guard.path().exists());
    }
    assert!(!monitor_alive_lock_path(store, &run2).exists());
    assert_eq!(probe_alive_lock(store, &run2), LivenessState::NotObserved);

    // Case 6: Directory masquerading as alive.lock -> Unknown (never Interrupted).
    let bad_lock = monitor_run_dir(store, &run2).join(MONITOR_ALIVE_LOCK_FILE);
    fs::create_dir(&bad_lock).unwrap();
    assert_eq!(probe_alive_lock(store, &run2), LivenessState::Unknown);
    let snap_unk = query_monitor_snapshot(store, 50).unwrap();
    let r2 = snap_unk
        .runs
        .iter()
        .find(|r| r.run_id == "run-lock-normal")
        .unwrap();
    assert_eq!(r2.liveness, LivenessState::Unknown);
    assert_eq!(r2.display_status, DisplayStatus::CreatedUnknown);
}

#[test]
fn p1_09_silence_89_90_120_seconds_and_verifying_worktree_stage() {
    let dir = ScopedDir::new("p1-09");
    let store = dir.path();
    let run_id = RunId::new("run-silent-09").unwrap();
    let base_ts = "2026-04-01T10:00:00Z";
    let base_unix = parse_rfc3339_unix_secs(base_ts).unwrap() as u64;
    let digest =
        Digest::new("sha256:0000000000000000000000000000000000000000000000000000000000000000")
            .unwrap();

    seed_run_record(store, &run_id, TASK, digest, base_ts);
    let _lock = AliveLockGuard::acquire(store, &run_id).unwrap();

    let mut live = MonitorLive::initial(run_id.clone(), Timestamp::new(base_ts).unwrap());
    live.stage = MonitorStage::Executing;
    live.last_event_at = Some(Timestamp::new(base_ts).unwrap());
    write_monitor_live_atomic(store, &live).unwrap();

    // 89s -> Running
    let s89 = query_monitor_snapshot_at(store, 50, base_unix + 89).unwrap();
    assert_eq!(s89.runs[0].display_status, DisplayStatus::Running);
    assert_eq!(s89.runs[0].silent_secs, Some(89));
    assert_eq!(s89.runs[0].next_actor, NextActor::Executor);

    // 90s -> RunningSilent (NOT failure, NOT interrupted)
    let s90 = query_monitor_snapshot_at(store, 50, base_unix + 90).unwrap();
    assert_eq!(s90.runs[0].display_status, DisplayStatus::RunningSilent);
    assert_eq!(s90.runs[0].silent_secs, Some(90));

    // 120s -> RunningSilent (NOT failure)
    let s120 = query_monitor_snapshot_at(store, 50, base_unix + 120).unwrap();
    assert_eq!(s120.runs[0].display_status, DisplayStatus::RunningSilent);
    assert_eq!(s120.runs[0].silent_secs, Some(120));

    // VerifyingWorktree stage must NOT be misclassified as executor developing!
    live.stage = MonitorStage::VerifyingWorktree;
    write_monitor_live_atomic(store, &live).unwrap();
    let s_verify = query_monitor_snapshot_at(store, 50, base_unix + 95).unwrap();
    assert_eq!(
        s_verify.runs[0].display_status,
        DisplayStatus::RunningSilent
    );
    assert_eq!(
        s_verify.runs[0].stage,
        Some(MonitorStage::VerifyingWorktree)
    );
    assert_eq!(s_verify.runs[0].next_actor, NextActor::Host);
    assert!(
        s_verify.runs[0]
            .status_note
            .contains("Host verifying worktree")
    );
    assert!(!s_verify.runs[0].status_note.contains("Executor running"));
}

#[test]
fn p1_10_corrupt_half_written_oversized_wrong_version_sidecars_degrade_safely() {
    let dir = ScopedDir::new("p1-10");
    let store = dir.path();

    let cases: [(&str, Vec<u8>); 6] = [
        (
            "run-deg-0",
            b"{\"schema\":\"pairtern.monitor.live.v1\"".to_vec(),
        ),
        ("run-deg-1", vec![0xff, 0xfe, 0x00, 0x01]),
        (
            "run-deg-2",
            format!("{{\"pad\":\"{}\"}}", "x".repeat(20_000)).into_bytes(),
        ),
        (
            "run-deg-3",
            json!({
                "schema": "pairtern.monitor.live.v99",
                "run_id": "run-deg-3",
                "stage": "executing",
                "updated_at": "2026-04-01T10:00:00Z",
                "observed_steps": 0,
                "recent_events": [],
                "untrusted_provisional": true
            })
            .to_string()
            .into_bytes(),
        ),
        (
            "run-deg-4",
            json!({
                "schema": MONITOR_LIVE_SCHEMA,
                "run_id": "run-deg-4",
                "stage": "executing",
                "updated_at": "2026-04-01T10:00:00Z",
                "observed_steps": 0,
                "recent_events": [],
                "untrusted_provisional": false
            })
            .to_string()
            .into_bytes(),
        ),
        (
            "run-deg-5",
            json!({
                "schema": MONITOR_LIVE_SCHEMA,
                "run_id": "run-deg-5",
                "stage": "executing",
                "updated_at": "2026-04-01T10:00:00Z",
                "observed_steps": 0,
                "recent_events": [],
                "untrusted_provisional": true,
                "unexpected_legacy": 1
            })
            .to_string()
            .into_bytes(),
        ),
    ];

    for (idx, (id_str, payload)) in cases.iter().enumerate() {
        let (run, _) = seed_sim_run_stage(
            store,
            id_str,
            SimulationScenario::Correct,
            "2026-04-01T10:00:00Z",
            "delivered",
        );
        let mon_dir = monitor_run_dir(store, &run.run_id);
        fs::create_dir_all(&mon_dir).unwrap();
        fs::write(mon_dir.join(MONITOR_LIVE_FILE), payload).unwrap();
        if idx == 0 {
            fs::write(
                mon_dir.join(MONITOR_META_FILE),
                format!("{{\"pad\":\"{}\"}}", "y".repeat(5000)),
            )
            .unwrap();
        }
    }

    let snap = query_monitor_snapshot(store, 50).unwrap();
    assert!(
        !snap.has_inconsistent,
        "bad sidecars must never make formal state inconsistent"
    );
    assert_eq!(snap.runs.len(), cases.len());
    for run in &snap.runs {
        assert!(run.sidecar_degraded);
        assert_eq!(run.formal_state, "awaiting_review");
        assert_eq!(run.display_status, DisplayStatus::AwaitingReview);
        assert!(run.stage.is_none());
        assert!(run.recent_events.is_empty());
    }
}

#[test]
fn p1_11_all_8_run_states_precedence_over_stale_live_and_ack_pending_no_rereview() {
    let dir = ScopedDir::new("p1-11");
    let store = dir.path();
    let ts_str = "2026-04-01T10:00:00Z";
    let ts = Timestamp::new(ts_str).unwrap();

    let plant_stale_live = |id: &RunId| {
        let mut live = MonitorLive::initial(id.clone(), ts.clone());
        live.stage = MonitorStage::Executing;
        live.active_step = Some("Step #99: editing stale.rs".to_string());
        write_monitor_live_atomic(store, &live).unwrap();
    };

    let (r_created, _) = seed_sim_run_stage(
        store,
        "state-01-created",
        SimulationScenario::Correct,
        ts_str,
        "created",
    );
    plant_stale_live(&r_created.run_id);

    let (r_await_rev, _) = seed_sim_run_stage(
        store,
        "state-02-await-rev",
        SimulationScenario::Correct,
        ts_str,
        "delivered",
    );
    plant_stale_live(&r_await_rev.run_id);

    let (r_rev_claimed, _) = seed_sim_run_stage(
        store,
        "state-03-rev-claimed",
        SimulationScenario::Correct,
        ts_str,
        "claimed",
    );
    plant_stale_live(&r_rev_claimed.run_id);

    let (r_await_exp, _) = seed_sim_run_stage(
        store,
        "state-04-await-exp",
        SimulationScenario::Failure,
        ts_str,
        "delivered",
    );
    plant_stale_live(&r_await_exp.run_id);

    let (r_exp_claimed, _) = seed_sim_run_stage(
        store,
        "state-05-exp-claimed",
        SimulationScenario::Failure,
        ts_str,
        "claimed",
    );
    plant_stale_live(&r_exp_claimed.run_id);

    let (r_ack_pending, _) = seed_sim_run_stage(
        store,
        "state-06-ack-pending",
        SimulationScenario::Flawed,
        ts_str,
        "resolved",
    );
    plant_stale_live(&r_ack_pending.run_id);

    let (r_completed, _) = seed_sim_run_stage(
        store,
        "state-07-completed",
        SimulationScenario::Correct,
        ts_str,
        "completed",
    );
    plant_stale_live(&r_completed.run_id);

    let (r_inconsistent, _) = seed_sim_run_stage(
        store,
        "state-08-inconsistent",
        SimulationScenario::Correct,
        ts_str,
        "created",
    );
    fs::write(
        seed_run_dir(store, &r_inconsistent.run_id).join("rogue.txt"),
        b"bad",
    )
    .unwrap();
    plant_stale_live(&r_inconsistent.run_id);

    let snap = query_monitor_snapshot(store, 50).unwrap();
    assert!(snap.has_inconsistent);
    let get = |id: &RunId| snap.runs.iter().find(|r| r.run_id == id.as_str()).unwrap();

    assert_eq!(
        get(&r_created.run_id).display_status,
        DisplayStatus::CreatedUnknown
    );
    assert_eq!(
        get(&r_await_rev.run_id).display_status,
        DisplayStatus::AwaitingReview
    );
    assert!(get(&r_await_rev.run_id).active_step.is_none());
    assert_eq!(
        get(&r_rev_claimed.run_id).display_status,
        DisplayStatus::ReviewClaimed
    );
    assert_eq!(
        get(&r_await_exp.run_id).display_status,
        DisplayStatus::AwaitingExplanation
    );
    assert_eq!(
        get(&r_exp_claimed.run_id).display_status,
        DisplayStatus::ExplanationClaimed
    );
    let ack_v = get(&r_ack_pending.run_id);
    assert_eq!(ack_v.display_status, DisplayStatus::AckPending);
    assert!(ack_v.verify_ack_only);
    assert!(ack_v.status_note.contains("do not re-review"));
    assert_eq!(
        get(&r_completed.run_id).display_status,
        DisplayStatus::CompletedAccepted
    );
    assert_eq!(
        get(&r_inconsistent.run_id).display_status,
        DisplayStatus::Inconsistent
    );
    assert_eq!(get(&r_inconsistent.run_id).next_actor, NextActor::Human);
}

#[test]
fn p1_12_notification_statuses_and_binding_mismatch_distinguished() {
    let dir = ScopedDir::new("p1-12");
    let store = dir.path();
    let ctx = HostContext::new(ORIGIN_UUID, ORIGIN_UUID).unwrap();
    let ts_str = "2026-04-01T10:00:00Z";
    let ts = Timestamp::new(ts_str).unwrap();

    let seed_notif_case =
        |id_str: &str| -> (RunRecord, DeliveryRecord, NotificationIntentRecord, PathBuf) {
            let (run, del_opt) = seed_sim_run_stage(
                store,
                id_str,
                SimulationScenario::Correct,
                ts_str,
                "delivered",
            );
            let del = del_opt.unwrap();
            let intent = NotificationIntentRecord::new(&run, &del, &ctx, ts.clone()).unwrap();
            let ndir = store
                .join(STORE_DIR_NAME)
                .join(NOTIFICATIONS_DIR_NAME)
                .join(run.run_id.as_str());
            fs::create_dir_all(&ndir).unwrap();
            fs::write(
                ndir.join(INTENT_FILE),
                serde_json::to_vec_pretty(&intent).unwrap(),
            )
            .unwrap();
            (run, del, intent, ndir)
        };

    // 1. Accepted
    let (r1, _, i1, d1) = seed_notif_case("notif-01-accepted");
    let rec1 = NotificationReceiptRecord::from_dispatch_result(
        &i1,
        &HostDispatchResult::Accepted { elapsed_ms: 5 },
        ts.clone(),
    );
    fs::write(
        d1.join(RECEIPT_FILE),
        serde_json::to_vec_pretty(&rec1).unwrap(),
    )
    .unwrap();

    // 2. Rejected
    let (r2, _, i2, d2) = seed_notif_case("notif-02-rejected");
    let rec2 = NotificationReceiptRecord::from_dispatch_result(
        &i2,
        &HostDispatchResult::Rejected {
            reason_code: SafeReasonCode::queue_rejected(),
            elapsed_ms: 4,
        },
        ts.clone(),
    );
    fs::write(
        d2.join(RECEIPT_FILE),
        serde_json::to_vec_pretty(&rec2).unwrap(),
    )
    .unwrap();

    // 3. Uncertain (timeout)
    let (r3, _, i3, d3) = seed_notif_case("notif-03-uncertain");
    let rec3 = NotificationReceiptRecord::from_dispatch_result(
        &i3,
        &HostDispatchResult::Timeout { elapsed_ms: 100 },
        ts.clone(),
    );
    fs::write(
        d3.join(RECEIPT_FILE),
        serde_json::to_vec_pretty(&rec3).unwrap(),
    )
    .unwrap();

    // 4. Missing receipt (missing_unknown)
    let (r4, _, _, _) = seed_notif_case("notif-04-missing");

    // 5. Receipt conflict (receipt_conflict.json)
    let (r5, _, i5, d5) = seed_notif_case("notif-05-conflict");
    let rec5 = NotificationReceiptRecord::from_dispatch_result(
        &i5,
        &HostDispatchResult::Rejected {
            reason_code: SafeReasonCode::queue_rejected(),
            elapsed_ms: 1,
        },
        ts.clone(),
    );
    let rec5_bytes = serde_json::to_vec_pretty(&rec5).unwrap();
    let rec5_digest = compute_sha256_digest(&rec5_bytes);
    fs::write(d5.join(RECEIPT_FILE), &rec5_bytes).unwrap();
    let conflict_json = json!({
        "version": 1,
        "event_id": i5.event_id.as_str(),
        "run_id": r5.run_id.as_str(),
        "origin_thread_id": i5.origin_thread_id.as_str(),
        "origin_session_uuid": i5.origin_session_uuid.as_str(),
        "colliding_receipt_digest": rec5_digest.as_str(),
        "observed_status": NotificationReceiptStatus::Accepted,
        "observed_uncertain_reason": null,
        "observed_reason_code": "accepted",
        "observed_elapsed_ms": 5,
        "recorded_at": ts_str
    });
    fs::write(
        d5.join("receipt_conflict.json"),
        serde_json::to_vec_pretty(&conflict_json).unwrap(),
    )
    .unwrap();

    // 6. Binding mismatch (tamper intent.json event_id)
    let (r6, _, _, d6) = seed_notif_case("notif-06-badbind");
    let mut intent_val: serde_json::Value =
        serde_json::from_slice(&fs::read(d6.join(INTENT_FILE)).unwrap()).unwrap();
    intent_val["event_id"] = json!(format!("evt-v1-{}", "0".repeat(64)));
    fs::write(
        d6.join(INTENT_FILE),
        serde_json::to_vec_pretty(&intent_val).unwrap(),
    )
    .unwrap();

    // 7. Receipt binding mismatch (valid intent, receipt with wrong event_id)
    let (r7, del7, i7, d7) = seed_notif_case("notif-07-badreceipt");
    let _expected_evt = compute_event_id(
        &r7,
        &del7,
        &SessionUuid::parse_canonical(ORIGIN_UUID).unwrap(),
    );
    let mut rec7_val = serde_json::to_value(NotificationReceiptRecord::from_dispatch_result(
        &i7,
        &HostDispatchResult::Accepted { elapsed_ms: 2 },
        ts,
    ))
    .unwrap();
    rec7_val["event_id"] = json!(format!("evt-v1-{}", "f".repeat(64)));
    fs::write(
        d7.join(RECEIPT_FILE),
        serde_json::to_vec_pretty(&rec7_val).unwrap(),
    )
    .unwrap();

    let snap = query_monitor_snapshot(store, 50).unwrap();
    assert!(!snap.has_inconsistent);
    let get = |id: &RunId| snap.runs.iter().find(|r| r.run_id == id.as_str()).unwrap();

    let n1 = get(&r1.run_id).notification.as_ref().unwrap();
    assert_eq!(n1.status, NotificationDisplayStatus::Accepted);
    assert!(n1.binding_valid);

    let n2 = get(&r2.run_id).notification.as_ref().unwrap();
    assert_eq!(n2.status, NotificationDisplayStatus::Rejected);
    assert_eq!(n2.reason_code.as_deref(), Some("queue_rejected"));

    let n3 = get(&r3.run_id).notification.as_ref().unwrap();
    assert_eq!(n3.status, NotificationDisplayStatus::Uncertain);
    assert_eq!(n3.uncertain_reason.as_deref(), Some("timeout"));

    let n4 = get(&r4.run_id).notification.as_ref().unwrap();
    assert_eq!(n4.status, NotificationDisplayStatus::MissingUnknown);
    assert_eq!(n4.detail_code.as_deref(), Some("missing_receipt"));

    let n5 = get(&r5.run_id).notification.as_ref().unwrap();
    assert_eq!(n5.status, NotificationDisplayStatus::Conflict);
    assert!(n5.binding_valid);
    assert_eq!(n5.detail_code.as_deref(), Some("receipt_conflict"));

    let n6 = get(&r6.run_id).notification.as_ref().unwrap();
    assert_eq!(n6.status, NotificationDisplayStatus::Conflict);
    assert!(!n6.binding_valid);
    assert_eq!(n6.detail_code.as_deref(), Some("intent_binding_mismatch"));
    assert_eq!(
        get(&r6.run_id).display_status,
        DisplayStatus::AwaitingReview
    );

    let n7 = get(&r7.run_id).notification.as_ref().unwrap();
    assert_eq!(n7.status, NotificationDisplayStatus::Conflict);
    assert!(!n7.binding_valid);
    assert_eq!(n7.detail_code.as_deref(), Some("receipt_binding_mismatch"));
}

#[test]
fn p1_12_live_handoff_receipt_collision_end_to_end() {
    let dir = ScopedDir::new("p1-12-e2e");
    let store = dir.path();
    let ctx = HostContext::new(ORIGIN_UUID, ORIGIN_UUID).unwrap();

    let r_conf_id = RunId::new("notif-e2e-conflict").unwrap();
    let store_clone = store.to_path_buf();
    let conf_id_clone = r_conf_id.clone();
    let colliding_host = MockHost::with_callback(
        HostDispatchResult::Accepted { elapsed_ms: 5 },
        move |_ctx, ev| {
            let fake_receipt = json!({
                "version": 1,
                "event_id": ev.event_id.as_str(),
                "run_id": conf_id_clone.as_str(),
                "origin_thread_id": ev.origin_thread_id.as_str(),
                "origin_session_uuid": ev.origin_session_uuid.as_str(),
                "status": "rejected",
                "uncertain_reason": null,
                "reason_code": "queue_rejected",
                "elapsed_ms": 1,
                "recorded_at": "2026-04-01T10:00:05Z"
            });
            fs::write(
                receipt_path(&store_clone, &conf_id_clone),
                serde_json::to_vec_pretty(&fake_receipt).unwrap(),
            )
            .unwrap();
        },
    );
    assert!(
        start_handoff(
            store,
            &ctx,
            HandoffStartOptions::with_run_id(SimulationScenario::Correct, r_conf_id.clone()),
            &colliding_host,
        )
        .is_err()
    );
    assert!(
        notification_dir(store, &r_conf_id)
            .join("receipt_conflict.json")
            .is_file()
    );
    assert!(intent_path(store, &r_conf_id).is_file());
    let snap = query_monitor_snapshot(store, 50).unwrap();
    let entry = snap
        .runs
        .iter()
        .find(|r| r.run_id == r_conf_id.as_str())
        .unwrap();
    assert_eq!(
        entry.notification.as_ref().unwrap().status,
        NotificationDisplayStatus::Conflict
    );
}

#[test]
fn p1_13_three_final_decisions_timestamps_no_merge_claim_and_tampered_artifact() {
    let dir = ScopedDir::new("p1-13");
    let store = dir.path();
    let ts_str = "2026-04-01T10:00:00Z";

    let (acc, _) = seed_sim_run_stage(
        store,
        "dec-01-acc",
        SimulationScenario::Correct,
        ts_str,
        "completed",
    );
    let (rej, _) = seed_sim_run_stage(
        store,
        "dec-02-rej",
        SimulationScenario::Flawed,
        ts_str,
        "completed",
    );
    let (fail, _) = seed_sim_run_stage(
        store,
        "dec-03-fail",
        SimulationScenario::Failure,
        ts_str,
        "completed",
    );

    // Seed verified v2 worktree summary artifact with 1 changed file and 1 command step.
    let run_wt_id = RunId::new("dec-04-wt").unwrap();
    let prompt_text = "Update src/lib.rs";
    let input_digest = compute_sha256_digest(prompt_text.as_bytes());
    let run_wt = seed_run_record(store, &run_wt_id, TASK, input_digest.clone(), ts_str);
    let obs = extract_native_observation("", StreamMetadataCounts::default(), 0);
    let summary = WorktreeDeliverySummary {
        schema: WORKTREE_SUMMARY_SCHEMA_V2.to_string(),
        worktree: r"D:\wt\demo".to_string(),
        session: AGY_SESSION_UUID.to_string(),
        model: MODEL.to_string(),
        baseline_digest: "sha256:0000000000000000000000000000000000000000000000000000000000000000"
            .to_string(),
        after_digest: "sha256:1111111111111111111111111111111111111111111111111111111111111111"
            .to_string(),
        head_oid: Some(SAMPLE_HEAD_OID.to_string()),
        allowed: vec!["src/lib.rs".to_string()],
        changes: vec![ChangedFileSummary {
            path: "src/lib.rs".to_string(),
            kind: "modified".to_string(),
            before_sha256: Some(
                "sha256:0000000000000000000000000000000000000000000000000000000000000000"
                    .to_string(),
            ),
            after_sha256: "sha256:2222222222222222222222222222222222222222222222222222222222222222"
                .to_string(),
        }],
        checks: Vec::new(),
        note: "untrusted summary".to_string(),
        native_observation: obs,
    };
    let art = DeliveryArtifact {
        version: PROTOCOL_VERSION,
        run_id: run_wt.run_id.clone(),
        task_id: run_wt.task_id.clone(),
        origin_thread_id: run_wt.origin_thread_id.clone(),
        message_id: MessageId::new("msg-final-1").unwrap(),
        input_digest,
        outcome: DeliveryOutcome::Success,
        scenario_label: "development".to_string(),
        produced_at: Timestamp::new(ts_str).unwrap(),
        payload: ArtifactPayload::Development(Submission {
            prompt: prompt_text.to_string(),
            proposal: Some(Proposal {
                text: serde_json::to_string(&summary).unwrap(),
                model: MODEL.to_string(),
                total_tokens: Some(15),
            }),
            failure: None,
            failure_details: None,
        }),
    };
    let payload_digest = seed_artifact_file(store, &art);
    seed_delivery_record(
        store,
        &run_wt,
        DeliveryOutcome::Success,
        payload_digest,
        ts_str,
    );

    let snap_ok = query_monitor_snapshot(store, 50).unwrap();
    let get_ok = |id: &RunId| {
        snap_ok
            .runs
            .iter()
            .find(|r| r.run_id == id.as_str())
            .unwrap()
    };

    let v_acc = get_ok(&acc.run_id);
    assert_eq!(v_acc.display_status, DisplayStatus::CompletedAccepted);
    assert!(v_acc.resolved_at.is_some());
    assert!(v_acc.acknowledged_at.is_some());
    assert!(
        v_acc
            .resolution_note
            .as_deref()
            .unwrap()
            .contains("does not imply merged")
    );

    let v_rej = get_ok(&rej.run_id);
    assert_eq!(v_rej.display_status, DisplayStatus::CompletedRejected);
    assert!(v_rej.resolved_at.is_some());
    assert!(v_rej.acknowledged_at.is_some());

    let v_fail = get_ok(&fail.run_id);
    assert_eq!(
        v_fail.display_status,
        DisplayStatus::CompletedFailureExplained
    );
    assert!(v_fail.resolved_at.is_some());
    assert!(v_fail.acknowledged_at.is_some());

    let v_wt = get_ok(&run_wt_id);
    assert!(v_wt.delivery_summary.as_ref().unwrap().verified);
    assert_eq!(
        v_wt.delivery_summary.as_ref().unwrap().changed_file_count,
        Some(1)
    );
    assert_eq!(
        v_wt.delivery_summary
            .as_ref()
            .unwrap()
            .changed_files_preview,
        vec!["src/lib.rs"]
    );

    // Tamper artifact bytes -> trusted summary MUST NOT return changes!
    let art_path = artifact_path(store, &run_wt_id);
    let mut raw = fs::read_to_string(&art_path).unwrap();
    raw.push(' ');
    fs::write(&art_path, raw).unwrap();

    let snap_tampered = query_monitor_snapshot(store, 50).unwrap();
    let v_wt_t = snap_tampered
        .runs
        .iter()
        .find(|r| r.run_id == run_wt_id.as_str())
        .unwrap();
    let summary_t = v_wt_t.delivery_summary.as_ref().unwrap();
    assert!(!summary_t.verified);
    assert!(summary_t.changed_file_count.is_none());
    assert!(summary_t.changed_files_preview.is_empty());
    assert!(summary_t.command_count.is_none());
}

#[test]
fn p1_14_over_50_runs_same_second_tiebreak_pending_priority_truncation() {
    let dir = ScopedDir::new("p1-14");
    let store = dir.path();

    let digest =
        Digest::new("sha256:0000000000000000000000000000000000000000000000000000000000000000")
            .unwrap();
    for i in 0..3u32 {
        let id = RunId::new(format!("pending-old-{i:02}")).unwrap();
        seed_run_record(store, &id, TASK, digest.clone(), "2026-04-01T08:00:00Z");
    }

    for i in 0..55u32 {
        let id = RunId::new(format!("hist-{i:03}")).unwrap();
        let sec = if i >= 52 { 52 } else { i };
        let ts = format!("2026-04-01T09:00:{sec:02}Z");
        let run = seed_run_record(store, &id, TASK, digest.clone(), &ts);
        let del = seed_delivery_record(store, &run, DeliveryOutcome::Success, digest.clone(), &ts);
        seed_claim_record(store, &del, &ts);
        let res = seed_resolution_record(
            store,
            &del,
            ResolutionDecision::Accepted,
            "ok",
            "checked",
            &ts,
        );
        seed_ack_record(store, &res, &ts);
    }

    let snap = query_monitor_snapshot(store, DEFAULT_MONITOR_SNAPSHOT_LIMIT).unwrap();
    assert_eq!(snap.total_runs, 58);
    assert_eq!(snap.pending_runs, 3);
    assert_eq!(snap.completed_runs, 55);
    assert_eq!(snap.runs.len(), 50);
    assert!(snap.truncated);
    assert_eq!(snap.omitted_runs, 8);

    // First 3 retained entries are ALL pending runs (sorted by run_key DESC for same second).
    assert_eq!(snap.runs[0].run_id, "pending-old-02");
    assert_eq!(snap.runs[1].run_id, "pending-old-01");
    assert_eq!(snap.runs[2].run_id, "pending-old-00");

    // Next 3 are the same-second newest completed runs sorted by run_key DESC!
    assert_eq!(snap.runs[3].run_id, "hist-054");
    assert_eq!(snap.runs[4].run_id, "hist-053");
    assert_eq!(snap.runs[5].run_id, "hist-052");
}

#[test]
fn p1_15_zero_secret_leakage_across_sidecars_and_snapshot() {
    let dir = ScopedDir::new("p1-15");
    let store = dir.path();
    let run_id = RunId::new("run-secret-15").unwrap();
    let ts_str = "2026-04-01T10:00:00Z";
    let ts = Timestamp::new(ts_str).unwrap();

    let secret_prompt = "PRIVATE_PROMPT_MARKER sk-live-987654321 ghp_SecretTokenAbcdef Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.aaaa.bbbb";
    let input_digest = compute_sha256_digest(secret_prompt.as_bytes());
    let run = seed_run_record(store, &run_id, TASK, input_digest.clone(), ts_str);
    let art = DeliveryArtifact {
        version: PROTOCOL_VERSION,
        run_id: run.run_id.clone(),
        task_id: run.task_id.clone(),
        origin_thread_id: run.origin_thread_id.clone(),
        message_id: MessageId::new("msg-final-1").unwrap(),
        input_digest,
        outcome: DeliveryOutcome::Success,
        scenario_label: "development".to_string(),
        produced_at: ts.clone(),
        payload: ArtifactPayload::Development(Submission {
            prompt: secret_prompt.to_string(),
            proposal: Some(Proposal {
                text: "PRIVATE_PROPOSAL_ANSWER ghp_AnswerLeak555".to_string(),
                model: MODEL.to_string(),
                total_tokens: Some(10),
            }),
            failure: None,
            failure_details: None,
        }),
    };
    let payload_digest = seed_artifact_file(store, &art);
    let del = seed_delivery_record(
        store,
        &run,
        DeliveryOutcome::Success,
        payload_digest,
        ts_str,
    );
    seed_claim_record(store, &del, ts_str);
    let res = seed_resolution_record(
        store,
        &del,
        ResolutionDecision::Accepted,
        "PRIVATE_VERDICT_REASON sk-verdict-secret",
        "PRIVATE_VERDICT_EVIDENCE ghp_VerdictSecret",
        ts_str,
    );
    seed_ack_record(store, &res, ts_str);

    // Sidecar meta + live with adversarial secret/ANSI injection through sanitized builders & L2 parser.
    let meta = MonitorMeta::new(
        run_id.clone(),
        "develop",
        MonitorActor::sanitized("codex", "Codex sk-actor-leak", None),
        MonitorActor::sanitized("gemini", "Gemini \x1b[31mANSI\x1b[0m", Some(MODEL)),
        None,
        None,
        Some(120),
        ts.clone(),
    );
    write_monitor_meta_once(store, &meta).unwrap();

    let secret_cmd_line = json!({
        "event": "step_update",
        "conversation_id": AGY_SESSION_UUID,
        "step_update": {
            "step_index": 2,
            "step_type": "tool",
            "state": "DONE",
            "tool_name": "run_command",
            "tool_info": {
                "name": "run_command",
                "parameters": {
                    "CommandLine": "curl -H 'Authorization: Bearer sk-cmd-leak999' https://secret.example/api \x1b[31mRED\x1b[0m"
                },
                "output": "Command exited with code 0\nCommand output:\nghp_CommandOutputLeak123\n"
            }
        }
    })
    .to_string();
    let mut agg = MonitorAggregator::new(run_id.clone(), ts.clone());
    if let Some(parsed) = parse_agy_live_event(secret_cmd_line.as_bytes()) {
        agg.record_event(parsed.into_normalized(ts));
    }
    write_monitor_live_atomic(store, &agg.snapshot_live()).unwrap();

    let meta_raw = fs::read_to_string(monitor_meta_path(store, &run_id)).unwrap();
    let live_raw = fs::read_to_string(monitor_live_path(store, &run_id)).unwrap();
    let snap = query_monitor_snapshot(store, 50).unwrap();
    let snap_json = serde_json::to_string(&snap).unwrap();
    let cli_frame = format_monitor_cli_frame(store, &snap);

    // Also verify real `pairtern monitor-snapshot` CLI output has zero leaks under isolated env.
    let cli_env_root = ScopedDir::new("p1-15-cli-env");
    let cli_env = create_synthetic_env_dirs(cli_env_root.path());
    let cli_out = isolated_pairtern_command(store, &cli_env)
        .args(["--store-root", store.to_str().unwrap(), "monitor-snapshot"])
        .output()
        .unwrap();
    assert_eq!(cli_out.status.code(), Some(0));
    let cli_json = String::from_utf8(cli_out.stdout).unwrap();

    let forbidden = [
        "sk-live-987654321",
        "ghp_SecretTokenAbcdef",
        "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
        "PRIVATE_PROMPT_MARKER",
        "sk-cmd-leak999",
        "ghp_CommandOutputLeak123",
        "PRIVATE_PROPOSAL_ANSWER",
        "ghp_AnswerLeak555",
        "PRIVATE_VERDICT_REASON",
        "sk-verdict-secret",
        "PRIVATE_VERDICT_EVIDENCE",
        "ghp_VerdictSecret",
        "sk-actor-leak",
        ORIGIN_UUID,
        AGY_SESSION_UUID,
        "\x1b[31m",
    ];
    for (surface, content) in [
        ("meta.json", &meta_raw),
        ("live.json", &live_raw),
        ("snapshot_json", &snap_json),
        ("cli_json", &cli_json),
        ("cli_frame", &cli_frame),
    ] {
        for needle in forbidden {
            assert!(
                !content.contains(needle),
                "secret/forbidden token '{needle}' leaked in {surface}: {content}"
            );
        }
    }
}

#[test]
fn p1_17_vendor_neutral_actor_pairs_codex_gemini_claude_codex_unknown() {
    let dir = ScopedDir::new("p1-17");
    let store = dir.path();
    let ts_str = "2026-04-01T10:00:00Z";
    let ts = Timestamp::new(ts_str).unwrap();
    let digest =
        Digest::new("sha256:0000000000000000000000000000000000000000000000000000000000000000")
            .unwrap();

    let pairs = [
        (
            "pair-01-codex-gemini",
            MonitorActor::sanitized("codex", "Codex", None),
            MonitorActor::sanitized("gemini", "Gemini", Some("gemini-4-neon-high")),
        ),
        (
            "pair-02-claude-codex",
            MonitorActor::sanitized("claude", "Claude", Some("claude-opus")),
            MonitorActor::sanitized("codex_cli", "Codex CLI", Some("gpt-5")),
        ),
        (
            "pair-03-unknown",
            MonitorActor::degraded_unknown(),
            MonitorActor::degraded_unknown(),
        ),
    ];

    for (name, orch, exec) in pairs {
        let id = RunId::new(name).unwrap();
        seed_run_record(store, &id, TASK, digest.clone(), ts_str);
        let meta = MonitorMeta::new(
            id,
            "worktree",
            orch,
            exec,
            Some("shared-repo".to_string()),
            Some(&["src/lib.rs".to_string()]),
            Some(300),
            ts.clone(),
        );
        write_monitor_meta_once(store, &meta).unwrap();
    }

    let snap = query_monitor_snapshot(store, 50).unwrap();
    assert_eq!(snap.runs.len(), 3);
    let frame = format_monitor_cli_frame(store, &snap);
    assert!(frame.contains("Codex -> Gemini (gemini-4-neon-high)"));
    assert!(frame.contains("Claude (claude-opus) -> Codex CLI (gpt-5)"));
    assert!(frame.contains("unknown -> unknown"));
}

#[test]
fn p1_20_preflight_error_window_and_query_independence() {
    let dir = ScopedDir::new("p1-20");
    let store = dir.path();
    let run_id = RunId::new("run-pf-20").unwrap();
    let run_ts = "2026-04-01T10:00:00Z";
    let err_ts = "2026-04-01T10:05:00Z";
    let err_unix = parse_rfc3339_unix_secs(err_ts).unwrap() as u64;
    let digest =
        Digest::new("sha256:0000000000000000000000000000000000000000000000000000000000000000")
            .unwrap();

    seed_run_record(store, &run_id, TASK, digest, run_ts);

    assert!(
        LastPreflightError::new(
            Timestamp::new(err_ts).unwrap(),
            "arbitrary_unlisted_code",
            "worktree",
            None,
        )
        .is_none()
    );

    let pf_err = LastPreflightError::new(
        Timestamp::new(err_ts).unwrap(),
        "worktree_dirty",
        "worktree",
        Some("linked-wt"),
    )
    .unwrap();
    write_last_preflight_error(store, &pf_err).unwrap();

    let snap_recent = query_monitor_snapshot_at(store, 50, err_unix + 300).unwrap();
    assert_eq!(
        snap_recent
            .last_preflight_error
            .as_ref()
            .map(|e| e.diagnostic_code.as_str()),
        Some("worktree_dirty")
    );

    let snap_expired = query_monitor_snapshot_at(store, 50, err_unix + 601).unwrap();
    assert!(snap_expired.last_preflight_error.is_none());

    let status = query_status(store, &run_id).unwrap();
    assert_eq!(status.state, RunState::Created);
}

#[test]
fn r1_path_isolation_blocked_init_before_and_after_lock_cancel_and_start_job() {
    let dir = ScopedDir::new("r1-isolation");
    let store = dir.path();
    let origin = OriginBinding::resolve(Some(ORIGIN_UUID)).unwrap();

    // Case A: Full start_job completes formal delivery BEFORE blocked before_init barrier opens.
    // After unblocking, cancelled monitor thread must leave zero lock, meta, or live files.
    {
        let run_id = RunId::new("r1-blocked-init").unwrap();
        let entered = Gate::new();
        let release = Gate::new();
        let exited = Gate::new();
        let entered_w = Arc::clone(&entered);
        let release_w = Arc::clone(&release);
        let exited_w = Arc::clone(&exited);
        let entered_in_worker = Arc::clone(&entered);

        let report = execute_proposal_monitored_with_hooks(
            store,
            &origin,
            run_id.clone(),
            "develop",
            "R1 blocked init formal delivery",
            MonitorActor::sanitized("codex", "Codex", None),
            MonitorActor::sanitized("gemini", "Gemini", Some(MODEL)),
            MonitorSessionConfig::default(),
            MonitorSessionHooks {
                before_init: Some(Box::new(move || {
                    entered_w.open();
                    release_w.wait();
                })),
                on_exit: Some(Box::new(move || exited_w.open())),
                ..MonitorSessionHooks::default()
            },
            move |_prompt, sink| {
                // Confirm monitor thread is actively blocked at before_init while formal worker finishes.
                assert!(entered_in_worker.wait_timeout(Duration::from_secs(5)));
                if let Some(s) = sink {
                    s.try_send_line(br#"{"event":"init","init":{}}"#.to_vec());
                }
                Ok(Proposal {
                    text: "Delivered before monitor init unblocked".into(),
                    model: MODEL.into(),
                    total_tokens: Some(11),
                })
            },
            |_| TransportObservation::CleanExit,
        )
        .unwrap();
        assert_eq!(report.delivery_outcome, DeliveryOutcome::Success);
        assert!(report.notification_accepted());
        assert_eq!(
            query_status(store, &run_id).unwrap().state,
            RunState::AwaitingReview
        );
        // Monitor thread is still blocked at before_init: zero lock, meta, or live files exist.
        assert!(!monitor_alive_lock_path(store, &run_id).exists());
        assert!(!monitor_meta_path(store, &run_id).exists());
        assert!(!monitor_live_path(store, &run_id).exists());

        // Release barrier after cancellation; worker must recheck cancellation and exit cleanly.
        release.open();
        assert!(exited.wait_timeout(Duration::from_secs(5)));

        // After unblocking cancelled session: no late lock, no meta, no late live activity.
        assert_eq!(probe_alive_lock(store, &run_id), LivenessState::NotObserved);
        assert!(!monitor_alive_lock_path(store, &run_id).exists());
        assert!(!monitor_meta_path(store, &run_id).exists());
        assert!(!monitor_live_path(store, &run_id).exists());
    }

    // Case B: Blocked right BEFORE lock acquisition -> finish/cancel -> unblock -> zero lock/live.
    {
        let run_id = RunId::new("r1-before-lock").unwrap();
        let entered = Gate::new();
        let release = Gate::new();
        let entered_w = Arc::clone(&entered);
        let release_w = Arc::clone(&release);
        let meta = MonitorMeta::new(
            run_id.clone(),
            "develop",
            MonitorActor::sanitized("codex", "Codex", None),
            MonitorActor::sanitized("gemini", "Gemini", None),
            None,
            None,
            Some(60),
            Timestamp::new("2026-04-01T10:00:00Z").unwrap(),
        );
        let mut sess = MonitorSession::start_with_hooks(
            store,
            meta,
            MonitorSessionConfig::default(),
            MonitorSessionHooks {
                before_lock: Some(Box::new(move || {
                    entered_w.open();
                    release_w.wait();
                })),
                ..MonitorSessionHooks::default()
            },
        )
        .unwrap();
        let done = sess.completion_handle();
        assert!(entered.wait_timeout(Duration::from_secs(5)));
        assert!(!monitor_alive_lock_path(store, &run_id).exists());

        // Caller finishes while background thread is blocked before lock acquisition (never waits!).
        sess.finish(MonitorStage::FinishedSuccess);
        assert!(!done.is_finished());

        release.open();
        assert!(done.wait_timeout(Duration::from_secs(5)));
        assert_eq!(probe_alive_lock(store, &run_id), LivenessState::NotObserved);
        assert!(!monitor_alive_lock_path(store, &run_id).exists());
        assert!(!monitor_meta_path(store, &run_id).exists());
        assert!(!monitor_live_path(store, &run_id).exists());
    }

    // Case C: Blocked right AFTER lock acquisition -> finish/cancel -> unblock -> acquired handle
    // is released & deleted immediately with zero late live activity!
    {
        let run_id = RunId::new("r1-after-lock").unwrap();
        let entered = Gate::new();
        let release = Gate::new();
        let entered_w = Arc::clone(&entered);
        let release_w = Arc::clone(&release);
        let meta = MonitorMeta::new(
            run_id.clone(),
            "worktree",
            MonitorActor::sanitized("codex", "Codex", None),
            MonitorActor::sanitized("gemini", "Gemini", None),
            Some("wt".to_string()),
            Some(&["src/lib.rs".to_string()]),
            Some(60),
            Timestamp::new("2026-04-01T10:00:00Z").unwrap(),
        );
        let mut sess = MonitorSession::start_with_hooks(
            store,
            meta,
            MonitorSessionConfig::default(),
            MonitorSessionHooks {
                after_lock: Some(Box::new(move || {
                    entered_w.open();
                    release_w.wait();
                })),
                ..MonitorSessionHooks::default()
            },
        )
        .unwrap();
        let done = sess.completion_handle();
        assert!(entered.wait_timeout(Duration::from_secs(5)));
        // Lock IS held right now on the background thread.
        assert_eq!(probe_alive_lock(store, &run_id), LivenessState::LockHeld);

        // Cancel/finish on caller thread while background thread holds lock behind barrier.
        sess.finish(MonitorStage::FinishedFailure);
        assert!(!done.is_finished());

        // Release barrier; worker must immediately recheck cancellation, release its own handle,
        // delete alive.lock, and write NO late meta/live files.
        release.open();
        assert!(done.wait_timeout(Duration::from_secs(5)));
        assert_eq!(probe_alive_lock(store, &run_id), LivenessState::NotObserved);
        assert!(!monitor_alive_lock_path(store, &run_id).exists());
        assert!(!monitor_meta_path(store, &run_id).exists());
        assert!(!monitor_live_path(store, &run_id).exists());
    }

    // Case D: Full start_job with blocked after_lock barrier completes formal delivery before
    // barrier opens, and dropping session releases the acquired handle cleanly.
    {
        let run_id = RunId::new("r1-startjob-after-lock").unwrap();
        let entered = Gate::new();
        let release = Gate::new();
        let exited = Gate::new();
        let entered_w = Arc::clone(&entered);
        let release_w = Arc::clone(&release);
        let exited_w = Arc::clone(&exited);
        let entered_in_worker = Arc::clone(&entered);

        let report = execute_proposal_monitored_with_hooks(
            store,
            &origin,
            run_id.clone(),
            "bundle",
            "R1 start_job after_lock isolation",
            MonitorActor::sanitized("codex", "Codex", None),
            MonitorActor::sanitized("gemini", "Gemini", Some(MODEL)),
            MonitorSessionConfig::default(),
            MonitorSessionHooks {
                after_lock: Some(Box::new(move || {
                    entered_w.open();
                    release_w.wait();
                })),
                on_exit: Some(Box::new(move || exited_w.open())),
                ..MonitorSessionHooks::default()
            },
            move |_prompt, _sink| {
                assert!(entered_in_worker.wait_timeout(Duration::from_secs(5)));
                Ok(Proposal {
                    text: r#"{"edits":[]}"#.into(),
                    model: MODEL.into(),
                    total_tokens: Some(8),
                })
            },
            |_| TransportObservation::CleanExit,
        )
        .unwrap();
        assert_eq!(report.delivery_outcome, DeliveryOutcome::Success);
        assert_eq!(probe_alive_lock(store, &run_id), LivenessState::LockHeld);

        release.open();
        assert!(exited.wait_timeout(Duration::from_secs(5)));
        assert_eq!(probe_alive_lock(store, &run_id), LivenessState::NotObserved);
        assert!(!monitor_alive_lock_path(store, &run_id).exists());
        assert!(!monitor_live_path(store, &run_id).exists());
    }
}

#[test]
fn r2_abnormal_and_sensitive_runs_subdirs_redacted_with_counts_and_readonly_preserved() {
    let dir = ScopedDir::new("r2-redaction");
    let store = dir.path();
    let runs_dir = store.join(STORE_DIR_NAME).join(RUNS_DIR_NAME);
    fs::create_dir_all(&runs_dir).unwrap();

    // Seed one normal control run and one syntax-valid sensitive run_id (to verify internal
    // binding/path lookup still resolves while display run_id is redacted).
    let normal_id = RunId::new("normal-control-01").unwrap();
    let digest =
        Digest::new("sha256:0000000000000000000000000000000000000000000000000000000000000000")
            .unwrap();
    seed_run_record(
        store,
        &normal_id,
        TASK,
        digest.clone(),
        "2026-04-01T10:00:00Z",
    );

    let sensitive_valid_id = RunId::new("sk-live-canarysecret999").unwrap();
    seed_run_record(
        store,
        &sensitive_valid_id,
        TASK,
        digest,
        "2026-04-01T10:00:01Z",
    );

    let abnormal_dirs = [
        "ghp_REVIEWCANARY123456789",
        "ghp_lowercanary987654321",
        "Bearer_CANARY_TOKEN_777",
        "bearer-lower-canary-888",
        "BadCaseInvalidDir",
    ];
    for name in abnormal_dirs {
        fs::create_dir_all(runs_dir.join(name)).unwrap();
    }

    let snap = query_monitor_snapshot(store, DEFAULT_MONITOR_SNAPSHOT_LIMIT).unwrap();
    assert!(snap.has_inconsistent);
    assert_eq!(snap.total_runs, 7);

    // Normal control run_id remains directly locatable.
    assert!(snap.runs.iter().any(|r| r.run_id == "normal-control-01"));

    // Syntax-valid sensitive run_id still resolves its internal formal record (`created`) while
    // its display run_id is replaced with a safe non-sensitive placeholder.
    let redacted_valid = snap
        .runs
        .iter()
        .find(|r| r.run_id.starts_with("[redacted-run-id-") && r.formal_state == "created")
        .expect("syntax-valid sensitive run should keep internal created state with redacted id");
    assert_eq!(redacted_valid.issue_count, 0);

    // Invalid directory entries preserve inconsistent state and issue_count > 0.
    let invalid_entries: Vec<_> = snap
        .runs
        .iter()
        .filter(|r| r.run_id.starts_with("[invalid-run-id-"))
        .collect();
    assert_eq!(invalid_entries.len(), 3);
    for entry in invalid_entries {
        assert_eq!(entry.formal_state, "inconsistent");
        assert_eq!(entry.display_status, DisplayStatus::Inconsistent);
        assert!(entry.issue_count >= 1);
    }

    let snap_json = serde_json::to_string(&snap).unwrap();
    let frame = format_monitor_cli_frame(store, &snap);

    let env_root = ScopedDir::new("r2-cli-env");
    let env_dirs = create_synthetic_env_dirs(env_root.path());
    let cli_out = isolated_pairtern_command(store, &env_dirs)
        .args(["--store-root", store.to_str().unwrap(), "monitor-snapshot"])
        .output()
        .unwrap();
    assert_eq!(cli_out.status.code(), Some(1));
    let cli_stdout = String::from_utf8(cli_out.stdout).unwrap();
    let cli_stderr = String::from_utf8(cli_out.stderr).unwrap();

    let canaries = [
        "ghp_REVIEWCANARY123456789",
        "REVIEWCANARY123456789",
        "ghp_lowercanary987654321",
        "lowercanary987654321",
        "sk-live-canarysecret999",
        "canarysecret999",
        "Bearer_CANARY_TOKEN_777",
        "CANARY_TOKEN_777",
        "bearer-lower-canary-888",
        "BadCaseInvalidDir",
    ];
    for (surface, text) in [
        ("snapshot_json", snap_json.as_str()),
        ("cli_frame", frame.as_str()),
        ("cli_stdout", cli_stdout.as_str()),
        ("cli_stderr", cli_stderr.as_str()),
    ] {
        for canary in canaries {
            assert!(
                !text.contains(canary),
                "canary '{canary}' leaked in {surface}: {text}"
            );
        }
    }
}

#[test]
fn r3_structured_step_correlation_paths_utf8_active_suffix_out_of_order_interleaved_legacy_v1() {
    let dir = ScopedDir::new("r3-steps");
    let store = dir.path();
    let ts1 = Timestamp::new("2026-04-01T10:00:01Z").unwrap();
    let ts2 = Timestamp::new("2026-04-01T10:00:02Z").unwrap();
    let ts3 = Timestamp::new("2026-04-01T10:00:03Z").unwrap();
    let ts4 = Timestamp::new("2026-04-01T10:00:04Z").unwrap();

    let step_read_line = |step_index: Option<u64>, state: &str, path: &str| -> Vec<u8> {
        let mut update = serde_json::Map::new();
        if let Some(idx) = step_index {
            update.insert("step_index".to_string(), json!(idx));
        }
        update.insert("step_type".to_string(), json!("tool"));
        update.insert("state".to_string(), json!(state));
        update.insert("tool_name".to_string(), json!("read_file"));
        update.insert(
            "tool_info".to_string(),
            json!({ "name": "read_file", "parameters": { "Path": path } }),
        );
        json!({ "event": "step_update", "step_update": update })
            .to_string()
            .into_bytes()
    };

    let long_a_path = format!("src/{}.rs", "a".repeat(135));
    let zh_path = "docs/中文多字节路径名称测试文件_一二三四五六七八九十_超长说明文档内容校验.md";
    let active_literal_path = "docs/notes (active)";

    // 1. Short path, 135-'a' filename (truncated <=120 bytes!), multibyte UTF-8, and trailing
    //    ` (active)` filename all correlate strictly by structured (step_id, step_lifecycle).
    for (label, path) in [
        ("short", "src/a.rs"),
        ("long-135a", long_a_path.as_str()),
        ("utf8-zh", zh_path),
        ("literal-active", active_literal_path),
    ] {
        let run_id = RunId::new(format!("r3-case-{label}")).unwrap();
        let mut agg = MonitorAggregator::new(run_id, ts1.clone());
        agg.advance_stage(MonitorStage::Executing, ts1.clone());

        let active_ev = parse_agy_live_event(&step_read_line(Some(1), "ACTIVE", path))
            .unwrap()
            .into_normalized(ts2.clone());
        assert_eq!(active_ev.step_id.as_deref(), Some("1"));
        assert_eq!(active_ev.step_lifecycle, Some(MonitorStepLifecycle::Active));
        assert!(active_ev.summary.len() <= MAX_EVENT_SUMMARY_BYTES);
        agg.record_event(active_ev);
        let snap_act = agg.snapshot_live();
        assert_eq!(snap_act.observed_steps, 1, "case={label}");
        assert!(
            snap_act.active_step.is_some(),
            "ACTIVE must set active_step even when path is truncated ({label})"
        );

        let done_ev = parse_agy_live_event(&step_read_line(Some(1), "DONE", path))
            .unwrap()
            .into_normalized(ts3.clone());
        assert_eq!(done_ev.step_id.as_deref(), Some("1"));
        assert_eq!(done_ev.step_lifecycle, Some(MonitorStepLifecycle::Done));
        assert!(done_ev.summary.len() <= MAX_EVENT_SUMMARY_BYTES);
        agg.record_event(done_ev);
        let snap_done = agg.snapshot_live();
        assert_eq!(snap_done.observed_steps, 1, "case={label}");
        assert!(
            snap_done.active_step.is_none(),
            "DONE must clear active_step even if filename ends with ` (active)` ({label})"
        );
    }

    // 2. Missing step_index (no binding) degrades safely without incrementing observed_steps or active_step.
    {
        let mut agg = MonitorAggregator::new(RunId::new("r3-no-index").unwrap(), ts1.clone());
        agg.advance_stage(MonitorStage::Executing, ts1.clone());
        let ev = parse_agy_live_event(&step_read_line(None, "ACTIVE", "src/a.rs"))
            .unwrap()
            .into_normalized(ts2.clone());
        assert!(ev.step_id.is_none());
        assert!(ev.step_lifecycle.is_none());
        agg.record_event(ev);
        let live = agg.snapshot_live();
        assert_eq!(live.observed_steps, 0);
        assert!(live.active_step.is_none());
    }

    // 3. Duplicate ACTIVE, duplicate DONE, and out-of-order DONE before ACTIVE (completion-first).
    {
        let mut agg = MonitorAggregator::new(RunId::new("r3-order").unwrap(), ts1.clone());
        agg.advance_stage(MonitorStage::Executing, ts1.clone());

        // Duplicate ACTIVE for step 1 -> observed_steps stays 1, single merged event.
        for ts in [&ts2, &ts3] {
            let ev = parse_agy_live_event(&step_read_line(Some(1), "ACTIVE", "src/dup.rs"))
                .unwrap()
                .into_normalized(ts.clone());
            agg.record_event(ev);
        }
        assert_eq!(agg.snapshot_live().observed_steps, 1);
        assert!(agg.snapshot_live().active_step.is_some());

        // Duplicate DONE for step 1 -> observed_steps stays 1, active_step cleared.
        for ts in [&ts3, &ts4] {
            let ev = parse_agy_live_event(&step_read_line(Some(1), "DONE", "src/dup.rs"))
                .unwrap()
                .into_normalized(ts.clone());
            agg.record_event(ev);
        }
        let after_dup_done = agg.snapshot_live();
        assert_eq!(after_dup_done.observed_steps, 1);
        assert!(after_dup_done.active_step.is_none());
        assert_eq!(
            after_dup_done
                .recent_events
                .iter()
                .filter(|e| e.step_id.as_deref() == Some("1"))
                .count(),
            1
        );

        // Out-of-order: step 2 receives DONE first, then late ACTIVE -> completion-first, no regression!
        let done2 = parse_agy_live_event(&step_read_line(Some(2), "DONE", "src/ooo.rs"))
            .unwrap()
            .into_normalized(ts3.clone());
        agg.record_event(done2);
        assert_eq!(agg.snapshot_live().observed_steps, 2);
        assert!(agg.snapshot_live().active_step.is_none());

        let late_active2 = parse_agy_live_event(&step_read_line(Some(2), "ACTIVE", "src/ooo.rs"))
            .unwrap()
            .into_normalized(ts4.clone());
        agg.record_event(late_active2);
        let after_ooo = agg.snapshot_live();
        assert_eq!(after_ooo.observed_steps, 2);
        assert!(
            after_ooo.active_step.is_none(),
            "late ACTIVE after DONE must never regress step back to active"
        );
        let s2 = after_ooo
            .recent_events
            .iter()
            .find(|e| e.step_id.as_deref() == Some("2"))
            .unwrap();
        assert_eq!(s2.step_lifecycle, Some(MonitorStepLifecycle::Done));
    }

    // 4. Two interleaved steps (both completion orders).
    {
        let mut agg = MonitorAggregator::new(RunId::new("r3-interleave").unwrap(), ts1.clone());
        agg.advance_stage(MonitorStage::Executing, ts1.clone());

        agg.record_event(
            parse_agy_live_event(&step_read_line(Some(10), "ACTIVE", "src/first.rs"))
                .unwrap()
                .into_normalized(ts1.clone()),
        );
        agg.record_event(
            parse_agy_live_event(&step_read_line(Some(20), "ACTIVE", "src/second.rs"))
                .unwrap()
                .into_normalized(ts2.clone()),
        );
        assert_eq!(agg.snapshot_live().observed_steps, 2);
        assert!(
            agg.snapshot_live()
                .active_step
                .as_deref()
                .unwrap()
                .contains("second.rs")
        );

        // Finish step 20 first -> active_step falls back to still-active step 10!
        agg.record_event(
            parse_agy_live_event(&step_read_line(Some(20), "DONE", "src/second.rs"))
                .unwrap()
                .into_normalized(ts3.clone()),
        );
        assert!(
            agg.snapshot_live()
                .active_step
                .as_deref()
                .unwrap()
                .contains("first.rs")
        );

        // Finish step 10 -> active_step becomes None.
        agg.record_event(
            parse_agy_live_event(&step_read_line(Some(10), "DONE", "src/first.rs"))
                .unwrap()
                .into_normalized(ts4.clone()),
        );
        assert!(agg.snapshot_live().active_step.is_none());
        assert_eq!(agg.snapshot_live().observed_steps, 2);
    }

    // 5. Legacy v1 live.json without step_id/step_lifecycle remains readable, and fieldless
    //    events with "Step #9: ... (active)" text never fabricate steps.
    {
        let legacy_id = RunId::new("r3-legacy-v1").unwrap();
        let digest =
            Digest::new("sha256:0000000000000000000000000000000000000000000000000000000000000000")
                .unwrap();
        seed_run_record(store, &legacy_id, TASK, digest, "2026-04-01T10:00:00Z");

        let legacy_live = json!({
            "schema": MONITOR_LIVE_SCHEMA,
            "run_id": legacy_id.as_str(),
            "stage": "executing",
            "updated_at": "2026-04-01T10:00:05Z",
            "last_event_at": "2026-04-01T10:00:05Z",
            "observed_steps": 1,
            "active_step": "Step #1: reading src/old.rs",
            "recent_events": [
                {
                    "at": "2026-04-01T10:00:05Z",
                    "kind": "file_read",
                    "summary": "Step #1: reading src/old.rs (active)",
                    "exit_code": null
                }
            ],
            "truncated_events": 0,
            "dropped_events": 0,
            "untrusted_provisional": true
        });
        let mon_dir = monitor_run_dir(store, &legacy_id);
        fs::create_dir_all(&mon_dir).unwrap();
        fs::write(
            mon_dir.join(MONITOR_LIVE_FILE),
            serde_json::to_vec(&legacy_live).unwrap(),
        )
        .unwrap();

        let snap = query_monitor_snapshot(store, 50).unwrap();
        let r = snap
            .runs
            .iter()
            .find(|r| r.run_id == legacy_id.as_str())
            .unwrap();
        assert!(!r.sidecar_degraded);
        assert_eq!(r.recent_events.len(), 1);
        assert!(r.recent_events[0].step_id.is_none());
        assert!(r.recent_events[0].step_lifecycle.is_none());

        // Feeding fieldless text-only event into MonitorAggregator must NOT fabricate steps!
        let mut agg = MonitorAggregator::new(legacy_id, ts1.clone());
        agg.advance_stage(MonitorStage::Executing, ts1);
        agg.record_event(NormalizedMonitorEvent::new(
            ts2,
            MonitorEventKind::FileRead,
            "Step #9: reading src/fake.rs (active)",
            None,
        ));
        let live = agg.snapshot_live();
        assert_eq!(live.observed_steps, 0);
        assert!(live.active_step.is_none());
        assert!(serde_json::to_vec(&live).unwrap().len() < 16_384);
    }
}

#[test]
fn r5_chinese_fallback_ux_stages_actors_silence_ack_decisions_and_vendor_switch() {
    let dir = ScopedDir::new("r5-zh-ux");
    let store = dir.path();
    let base_ts = "2026-04-01T10:00:00Z";
    let base_unix = parse_rfc3339_unix_secs(base_ts).unwrap() as u64;
    let ts = Timestamp::new(base_ts).unwrap();
    let digest =
        Digest::new("sha256:0000000000000000000000000000000000000000000000000000000000000000")
            .unwrap();

    // 1. Live run with dynamic Claude -> Codex CLI actors to test silence 89s / 90s / 120s.
    let run_live_id = RunId::new("r5-live-vendor-switch").unwrap();
    seed_run_record(store, &run_live_id, TASK, digest.clone(), base_ts);
    let _lock = AliveLockGuard::acquire(store, &run_live_id).unwrap();
    let meta_claude = MonitorMeta::new(
        run_live_id.clone(),
        "worktree",
        MonitorActor::sanitized("claude", "Claude", Some("claude-opus")),
        MonitorActor::sanitized("codex_cli", "Codex CLI", Some("gpt-5")),
        Some("demo-wt".to_string()),
        Some(&["src/lib.rs".to_string()]),
        Some(300),
        ts.clone(),
    );
    write_monitor_meta_once(store, &meta_claude).unwrap();
    let mut live = MonitorLive::initial(run_live_id.clone(), ts.clone());
    live.stage = MonitorStage::Executing;
    live.last_event_at = Some(ts.clone());
    write_monitor_live_atomic(store, &live).unwrap();

    // 2. Pending ACK run (do not re-review) + Interrupted run (do not auto-redispatch)
    let (r_ack, del_ack) = seed_sim_run_stage(
        store,
        "r5-ack-pending",
        SimulationScenario::Correct,
        base_ts,
        "resolved",
    );
    let ctx = HostContext::new(ORIGIN_UUID, ORIGIN_UUID).unwrap();
    let intent =
        NotificationIntentRecord::new(&r_ack, &del_ack.unwrap(), &ctx, ts.clone()).unwrap();
    let rec = NotificationReceiptRecord::from_dispatch_result(
        &intent,
        &HostDispatchResult::Accepted { elapsed_ms: 5 },
        ts.clone(),
    );
    let ndir = notification_dir(store, &r_ack.run_id);
    fs::create_dir_all(&ndir).unwrap();
    fs::write(
        ndir.join(INTENT_FILE),
        serde_json::to_vec_pretty(&intent).unwrap(),
    )
    .unwrap();
    fs::write(
        ndir.join(RECEIPT_FILE),
        serde_json::to_vec_pretty(&rec).unwrap(),
    )
    .unwrap();

    let run_int_id = RunId::new("r5-interrupted").unwrap();
    seed_run_record(store, &run_int_id, TASK, digest, base_ts);
    fs::create_dir_all(monitor_run_dir(store, &run_int_id)).unwrap();
    fs::write(monitor_alive_lock_path(store, &run_int_id), b"").unwrap();

    // 3. All 3 final decisions (accepted / rejected / failure_explained).
    let _ = seed_sim_run_stage(
        store,
        "r5-done-accepted",
        SimulationScenario::Correct,
        base_ts,
        "completed",
    );
    let _ = seed_sim_run_stage(
        store,
        "r5-done-rejected",
        SimulationScenario::Flawed,
        base_ts,
        "completed",
    );
    let _ = seed_sim_run_stage(
        store,
        "r5-done-explained",
        SimulationScenario::Failure,
        base_ts,
        "completed",
    );

    // Check 89s (normal running) vs 90s & 120s (silent >= 90s non-failure) in Chinese frame.
    let snap_89 = query_monitor_snapshot_at(store, 50, base_unix + 89).unwrap();
    let frame_89 = format_monitor_cli_frame(store, &snap_89);
    assert!(frame_89.contains("建档→执行→原会话复核→结束"));
    assert!(frame_89.contains("主状态=运行中"));
    assert!(frame_89.contains("当前责任方=执行端(Codex CLI)"));
    assert!(frame_89.contains("Claude (claude-opus) -> Codex CLI (gpt-5)"));
    assert!(frame_89.contains("正常等待中"));

    for secs in [90u64, 120u64] {
        let snap = query_monitor_snapshot_at(store, 50, base_unix + secs).unwrap();
        let frame = format_monitor_cli_frame(store, &snap);
        assert!(frame.contains("静默≥90秒非失败") || frame.contains("静默≥90秒，非失败"));
        assert!(frame.contains("中断勿重派"));
        assert!(frame.contains("待 ACK 不重审"));
        assert!(frame.contains("通知非验收"));
        assert!(
            frame.contains("裁决与合并整合分离")
                || frame.contains("裁决已接受/已处理与合并整合分离")
        );
        assert!(frame.contains("已接受（未自动合并/提交）"));
        assert!(frame.contains("已拒绝（未接受/未整合）"));
        assert!(frame.contains("失败已说明（无已接受交付）"));
    }
}

#[test]
fn r6_doctor_print_profile_strict_env_isolation_and_synthetic_candidates() {
    let fx = ScopedDir::new("r6-doctor-iso");
    let work_cwd = fx.path().join("empty-cwd");
    let env_root = fx.path().join("synthetic-env");
    fs::create_dir_all(&work_cwd).unwrap();
    let env_dirs = create_synthetic_env_dirs(&env_root);

    // Plant strictly synthetic NON-EXECUTABLE dummy bytes as fake candidates.
    let fake_agy_dir = env_dirs
        .local_app
        .join("Programs")
        .join("Antigravity")
        .join("bin");
    let fake_codex_dir = env_dirs.local_app.join("Programs").join("Codex");
    let fake_git_dir = env_dirs.program_files.join("Git").join("cmd");
    fs::create_dir_all(&fake_agy_dir).unwrap();
    fs::create_dir_all(&fake_codex_dir).unwrap();
    fs::create_dir_all(&fake_git_dir).unwrap();

    let agy_bytes = b"PAIRTERN-R6-NONEXEC-FAKE-AGY-PAYLOAD\n";
    let codex_bytes = b"PAIRTERN-R6-NONEXEC-FAKE-CODEX-PAYLOAD\n";
    let git_bytes = b"PAIRTERN-R6-NONEXEC-FAKE-GIT-PAYLOAD\n";

    let fake_agy = fake_agy_dir.join("agy.exe");
    let fake_codex = fake_codex_dir.join("codex.exe");
    let fake_git = fake_git_dir.join("git.exe");
    fs::write(&fake_agy, agy_bytes).unwrap();
    fs::write(&fake_codex, codex_bytes).unwrap();
    fs::write(&fake_git, git_bytes).unwrap();

    let expected_agy_sha512 = format!("{:x}", Sha512::digest(agy_bytes));
    let expected_codex_sha256 = format!("{:x}", Sha256::digest(codex_bytes));
    let expected_git_sha256 = format!("{:x}", Sha256::digest(git_bytes));

    let out = isolated_pairtern_command(&work_cwd, &env_dirs)
        .args(["handoff", "doctor", "--print-profile"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(!work_cwd.join(STORE_DIR_NAME).exists());

    let val: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["ok"], true);
    assert_eq!(val["saved"], false);
    assert_eq!(val["trusted"], false);
    assert_eq!(val["executed_unknown_programs"], false);

    let agy_cands = val["candidates"]["agy"].as_array().unwrap();
    let codex_cands = val["candidates"]["codex"].as_array().unwrap();
    let git_cands = val["candidates"]["git"].as_array().unwrap();
    assert_eq!(agy_cands.len(), 1);
    assert_eq!(codex_cands.len(), 1);
    assert_eq!(git_cands.len(), 1);

    assert_eq!(agy_cands[0]["path"], fake_agy.to_string_lossy().as_ref());
    assert_eq!(agy_cands[0]["sha512"], expected_agy_sha512);
    assert!(agy_cands[0]["version"].is_null());
    assert_eq!(agy_cands[0]["matches_existing_pin"], false);
    assert_eq!(agy_cands[0]["version_confirmation_required"], true);

    assert_eq!(
        codex_cands[0]["path"],
        fake_codex.to_string_lossy().as_ref()
    );
    assert_eq!(codex_cands[0]["sha256"], expected_codex_sha256);

    assert_eq!(git_cands[0]["path"], fake_git.to_string_lossy().as_ref());
    assert_eq!(git_cands[0]["sha256"], expected_git_sha256);

    // Every discovered candidate must lie strictly under our synthetic isolated env_root.
    let root_prefix = env_root.to_string_lossy().to_ascii_lowercase();
    for cand in agy_cands
        .iter()
        .chain(codex_cands.iter())
        .chain(git_cands.iter())
    {
        let p = cand["path"].as_str().unwrap().to_ascii_lowercase();
        assert!(
            p.starts_with(&root_prefix),
            "candidate path '{p}' escaped synthetic env root '{root_prefix}'"
        );
    }
}

fn http_get_local_snapshot(port: u16) -> (u16, serde_json::Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect loopback");
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let req = format!(
        "GET /api/snapshot HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8(raw).expect("utf8 http response");
    let (head, body) = text.split_once("\r\n\r\n").expect("http framing");
    let status = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u16>()
        .unwrap();
    (status, serde_json::from_str(body).expect("valid json body"))
}

#[test]
fn m38c_task_metadata_e2e_flow_chinese_partial_omission_no_inference_same_code_and_web_snapshot() {
    let fx = ScopedDir::new("m38c-e2e");
    let store = fx.path().join("store");
    fs::create_dir_all(&store).unwrap();
    let origin = OriginBinding::resolve(Some(ORIGIN_UUID)).unwrap();

    let run_worktree_case =
        |label: &str, run_id_str: &str, payload: serde_json::Value, new_val: u32| -> RunId {
            let wt_fx = ScopedDir::new(label);
            let main_wt = wt_fx.path().join("main");
            let common = main_wt.join(".git");
            let gitdir = common.join("worktrees").join("wt1");
            let wt = wt_fx.path().join("TASK-888-linked-proj");
            fs::create_dir_all(common.join("info")).unwrap();
            fs::create_dir_all(&gitdir).unwrap();
            fs::create_dir_all(wt.join("src")).unwrap();
            fs::write(
                wt.join(".git"),
                format!("gitdir: {}\n", gitdir.to_str().unwrap().replace('\\', "/")),
            )
            .unwrap();
            fs::write(
                gitdir.join("gitdir"),
                format!("{}\n", wt.join(".git").to_str().unwrap().replace('\\', "/")),
            )
            .unwrap();
            fs::write(gitdir.join("commondir"), "../..\n").unwrap();
            fs::write(gitdir.join("HEAD"), format!("{SAMPLE_HEAD_OID}\n")).unwrap();
            fs::write(common.join("info").join("exclude"), "# base\n").unwrap();
            fs::write(wt.join("src").join("lib.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();

            let rev = format!(
                "{}\n{}\n{}\ntrue\nfalse\n{SAMPLE_HEAD_OID}\n",
                wt.display(),
                gitdir.display(),
                common.display()
            )
            .into_bytes();
            let list = format!(
                "worktree {}\nHEAD {SAMPLE_HEAD_OID}\n\nworktree {}\nHEAD {SAMPLE_HEAD_OID}\n",
                main_wt.display(),
                wt.display()
            )
            .into_bytes();
            let status = Arc::new(Mutex::new(Vec::new()));
            let runner = MockGitRunner {
                rev_parse: rev,
                wt_list: list,
                status: Arc::clone(&status),
            };

            let mut obj = payload.as_object().unwrap().clone();
            obj.insert("worktree".to_string(), json!(wt.to_str().unwrap()));
            let req = parse_worktree_request(serde_json::Value::Object(obj).to_string().as_bytes())
                .expect("valid request");
            let run_id = RunId::new(run_id_str).unwrap();
            let meta_path = monitor_meta_path(&store, &run_id);
            let st_clone = Arc::clone(&status);
            let report = execute_worktree_with_git_deps(
                &store,
                &origin,
                run_id.clone(),
                &req,
                MODEL,
                &runner,
                move |cwd, _, _| {
                    assert!(
                        wait_until(Duration::from_secs(3), || meta_path.is_file()),
                        "monitor worker must persist meta.json for {run_id_str}"
                    );
                    fs::write(
                        cwd.join("src").join("lib.rs"),
                        format!("pub fn v() -> u32 {{ {new_val} }}\n"),
                    )
                    .unwrap();
                    *st_clone.lock().unwrap() = b" M src/lib.rs\0".to_vec();
                    Ok((valid_worktree_ndjson(cwd), 0))
                },
                |_| TransportObservation::CleanExit,
            )
            .expect("worktree dispatch succeeds");
            assert_eq!(report.delivery_outcome, DeliveryOutcome::Success);
            assert!(wait_until(Duration::from_secs(3), || {
                !monitor_alive_lock_path(&store, &run_id).exists()
            }));
            run_id
        };

    // 1. Full Chinese title + task_code
    let run_both_a = run_worktree_case(
        "m38c-both-a",
        "m38c-run-both-a",
        json!({
            "prompt": "Update v() to 2",
            "allowed": ["src/lib.rs"],
            "timeout_secs": 120,
            "task_code": "TASK-042-PTERN-M38C-METADATA-V1",
            "task_title": "补齐业务任务编号与中文单行标题"
        }),
        2,
    );

    // 2. Same task_code on a DIFFERENT run_id -> must stay completely independent!
    let run_both_b = run_worktree_case(
        "m38c-both-b",
        "m38c-run-both-b",
        json!({
            "prompt": "Update v() to 3",
            "allowed": ["src/lib.rs"],
            "timeout_secs": 120,
            "task_code": "TASK-042-PTERN-M38C-METADATA-V1",
            "task_title": "同一编号第二次独立运行"
        }),
        3,
    );

    // 3. Only task_code (task_title omitted)
    let run_code_only = run_worktree_case(
        "m38c-code-only",
        "m38c-run-code-only",
        json!({
            "prompt": "Update v() to 4",
            "allowed": ["src/lib.rs"],
            "timeout_secs": 120,
            "task_code": "M38C_042.only"
        }),
        4,
    );

    // 4. Only Chinese task_title (task_code omitted)
    let run_title_only = run_worktree_case(
        "m38c-title-only",
        "m38c-run-title-only",
        json!({
            "prompt": "Update v() to 5",
            "allowed": ["src/lib.rs"],
            "timeout_secs": 120,
            "task_title": "仅含中文标题无编号"
        }),
        5,
    );

    // 5. Both omitted, with tempting TASK-999 in prompt, TASK-888 in worktree name, job-777 in run_id -> MUST NOT infer!
    let run_none = run_worktree_case(
        "m38c-none",
        "job-777-no-infer",
        json!({
            "prompt": "# TASK-999-DO-NOT-INFER\n请勿从 prompt 推测标题",
            "allowed": ["src/lib.rs"],
            "timeout_secs": 120
        }),
        6,
    );

    // 6. Other entry points (develop, bundle, simulation) omit both fields by default.
    let run_dev = RunId::new("m38c-run-dev").unwrap();
    let dev_meta_path = monitor_meta_path(&store, &run_dev);
    execute_proposal_monitored_with_deps(
        &store,
        &origin,
        run_dev.clone(),
        "develop",
        "TASK-555: develop prompt",
        MonitorActor::sanitized("codex", "Codex", None),
        MonitorActor::sanitized("gemini", "Gemini", Some(MODEL)),
        move |_, _| {
            assert!(wait_until(Duration::from_secs(3), || dev_meta_path.is_file()));
            Ok(Proposal {
                text: "proposal".into(),
                model: MODEL.into(),
                total_tokens: Some(10),
            })
        },
        |_| TransportObservation::CleanExit,
    )
    .unwrap();
    let sim = run_simulation(&store, SimulationScenario::Correct, None).unwrap();

    // 7. Vendor-neutral non-Codex/Gemini meta with task metadata.
    let (claude_run, _) = seed_sim_run_stage(
        &store,
        "m38c-run-claude",
        SimulationScenario::Correct,
        "2026-04-01T12:00:00Z",
        "delivered",
    );
    let claude_meta = MonitorMeta::new(
        claude_run.run_id.clone(),
        "worktree",
        MonitorActor::sanitized("claude", "Claude", Some("claude-sonnet")),
        MonitorActor::sanitized("codex_cli", "Codex CLI", Some("gpt-5")),
        Some("neutral-wt".to_string()),
        Some(&["src/lib.rs".to_string()]),
        Some(180),
        Timestamp::new("2026-04-01T12:00:00Z").unwrap(),
    )
    .with_task_metadata(
        Some("VENDOR-NEUTRAL-01".to_string()),
        Some("厂商中性任务标题".to_string()),
    );
    write_monitor_meta_once(&store, &claude_meta).unwrap();

    // Check raw meta.json omission & presence on disk.
    let raw_meta_both: serde_json::Value =
        serde_json::from_slice(&fs::read(monitor_meta_path(&store, &run_both_a)).unwrap()).unwrap();
    assert_eq!(
        raw_meta_both["task_code"],
        "TASK-042-PTERN-M38C-METADATA-V1"
    );
    assert_eq!(
        raw_meta_both["task_title"],
        "补齐业务任务编号与中文单行标题"
    );

    let raw_meta_code_only: serde_json::Value =
        serde_json::from_slice(&fs::read(monitor_meta_path(&store, &run_code_only)).unwrap())
            .unwrap();
    assert_eq!(raw_meta_code_only["task_code"], "M38C_042.only");
    assert!(raw_meta_code_only.get("task_title").is_none());

    let raw_meta_title_only: serde_json::Value =
        serde_json::from_slice(&fs::read(monitor_meta_path(&store, &run_title_only)).unwrap())
            .unwrap();
    assert!(raw_meta_title_only.get("task_code").is_none());
    assert_eq!(raw_meta_title_only["task_title"], "仅含中文标题无编号");

    let raw_meta_none: serde_json::Value =
        serde_json::from_slice(&fs::read(monitor_meta_path(&store, &run_none)).unwrap()).unwrap();
    assert!(raw_meta_none.get("task_code").is_none());
    assert!(raw_meta_none.get("task_title").is_none());

    let raw_meta_dev: serde_json::Value =
        serde_json::from_slice(&fs::read(monitor_meta_path(&store, &run_dev)).unwrap()).unwrap();
    assert!(raw_meta_dev.get("task_code").is_none());
    assert!(raw_meta_dev.get("task_title").is_none());

    // Verify formal runs/<run_id> purity (no extra files added).
    let canonical = BTreeSet::from([
        RUN_FILE.to_string(),
        DELIVERY_FILE.to_string(),
        CLAIM_FILE.to_string(),
        RESOLUTION_FILE.to_string(),
        ACK_FILE.to_string(),
    ]);
    for id in [
        &run_both_a,
        &run_both_b,
        &run_code_only,
        &run_title_only,
        &run_none,
    ] {
        assert!(canonical_run_files(&store, id).is_subset(&canonical));
    }

    // Check query_monitor_snapshot + serialized JSON omission rules.
    let snap = query_monitor_snapshot(&store, DEFAULT_MONITOR_SNAPSHOT_LIMIT).unwrap();
    assert_eq!(snap.total_runs, 8);
    assert!(!snap.has_inconsistent);
    let snap_json: serde_json::Value = serde_json::to_value(&snap).unwrap();
    let find_json = |id: &RunId| {
        snap_json["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["run_id"] == id.as_str())
            .unwrap()
            .clone()
    };

    let j_a = find_json(&run_both_a);
    let j_b = find_json(&run_both_b);
    assert_ne!(j_a["run_id"], j_b["run_id"]);
    assert_eq!(j_a["task_code"], "TASK-042-PTERN-M38C-METADATA-V1");
    assert_eq!(j_a["task_title"], "补齐业务任务编号与中文单行标题");
    assert_eq!(j_b["task_code"], "TASK-042-PTERN-M38C-METADATA-V1");
    assert_eq!(j_b["task_title"], "同一编号第二次独立运行");

    let j_code = find_json(&run_code_only);
    assert_eq!(j_code["task_code"], "M38C_042.only");
    assert!(j_code.get("task_title").is_none());

    let j_title = find_json(&run_title_only);
    assert!(j_title.get("task_code").is_none());
    assert_eq!(j_title["task_title"], "仅含中文标题无编号");

    for omitted_id in [&run_none, &run_dev, &sim.run_id] {
        let j = find_json(omitted_id);
        assert!(j.get("task_code").is_none());
        assert!(j.get("task_title").is_none());
    }

    let j_claude = find_json(&claude_run.run_id);
    assert_eq!(j_claude["task_code"], "VENDOR-NEUTRAL-01");
    assert_eq!(j_claude["task_title"], "厂商中性任务标题");

    // Verify existing Local Web GET /api/snapshot exposes exact same task_code/task_title fields.
    let server = MonitorWebServer::bind(
        MonitorStoreMode::Explicit(store.clone()),
        MonitorServerConfig::default(),
    )
    .expect("bind local web monitor")
    .spawn()
    .expect("spawn local web monitor");
    let (status_code, web_body) = http_get_local_snapshot(server.port());
    server.shutdown();
    server.join();
    assert_eq!(status_code, 200);
    let web_runs = web_body["snapshot"]["runs"].as_array().unwrap();
    assert_eq!(web_runs.len(), 8);
    let web_a = web_runs
        .iter()
        .find(|r| r["run_id"] == run_both_a.as_str())
        .unwrap();
    let web_b = web_runs
        .iter()
        .find(|r| r["run_id"] == run_both_b.as_str())
        .unwrap();
    let web_none = web_runs
        .iter()
        .find(|r| r["run_id"] == run_none.as_str())
        .unwrap();
    assert_eq!(web_a["task_code"], "TASK-042-PTERN-M38C-METADATA-V1");
    assert_eq!(web_a["task_title"], "补齐业务任务编号与中文单行标题");
    assert_eq!(web_b["task_code"], "TASK-042-PTERN-M38C-METADATA-V1");
    assert_eq!(web_b["task_title"], "同一编号第二次独立运行");
    assert!(web_none.get("task_code").is_none());
    assert!(web_none.get("task_title").is_none());
}

#[test]
fn m38c_legacy_meta_malicious_tampering_and_meta_write_failure_preserve_formal_state() {
    let fx = ScopedDir::new("m38c-resilience");
    let store = fx.path().join("store");
    fs::create_dir_all(&store).unwrap();

    // 1. Legacy meta.json (no task_code/task_title keys) loads cleanly with sidecar_degraded == false.
    let (legacy_run, _) = seed_sim_run_stage(
        &store,
        "m38c-legacy-meta-01",
        SimulationScenario::Correct,
        "2026-04-01T10:00:00Z",
        "delivered",
    );
    let legacy_dir = monitor_run_dir(&store, &legacy_run.run_id);
    fs::create_dir_all(&legacy_dir).unwrap();
    let legacy_meta_json = json!({
        "schema": MONITOR_META_SCHEMA,
        "run_id": legacy_run.run_id.as_str(),
        "mode": "worktree",
        "orchestrator": { "kind": "codex", "label": "Codex" },
        "executor": { "kind": "gemini", "label": "Gemini", "model": MODEL },
        "workspace_label": "legacy-wt",
        "allowed_count": 1,
        "allowed_preview": ["src/lib.rs"],
        "timeout_secs": 120,
        "started_at": "2026-04-01T10:00:00Z"
    });
    fs::write(
        monitor_meta_path(&store, &legacy_run.run_id),
        serde_json::to_vec(&legacy_meta_json).unwrap(),
    )
    .unwrap();

    let snap_legacy = query_monitor_snapshot(&store, DEFAULT_MONITOR_SNAPSHOT_LIMIT).unwrap();
    let v_legacy = snap_legacy
        .runs
        .iter()
        .find(|r| r.run_id == legacy_run.run_id.as_str())
        .unwrap();
    assert!(!v_legacy.sidecar_degraded);
    assert_eq!(v_legacy.source, "monitored");
    assert_eq!(v_legacy.workspace_label.as_deref(), Some("legacy-wt"));
    assert_eq!(v_legacy.task_code, None);
    assert_eq!(v_legacy.task_title, None);
    let v_legacy_json = serde_json::to_value(v_legacy).unwrap();
    assert!(v_legacy_json.get("task_code").is_none());
    assert!(v_legacy_json.get("task_title").is_none());

    // 2. Tampered / malicious meta.json payloads MUST degrade safely without changing formal state or leaking.
    let (tamper_run, _) = seed_sim_run_stage(
        &store,
        "m38c-tamper-meta-01",
        SimulationScenario::Correct,
        "2026-04-01T10:05:00Z",
        "delivered",
    );
    let tamper_dir = monitor_run_dir(&store, &tamper_run.run_id);
    fs::create_dir_all(&tamper_dir).unwrap();
    let tamper_path = monitor_meta_path(&store, &tamper_run.run_id);
    let rid = tamper_run.run_id.as_str();

    let malicious_metas: Vec<(&str, String)> = vec![
        (
            "null_code",
            json!({
                "schema": MONITOR_META_SCHEMA, "run_id": rid, "mode": "worktree",
                "orchestrator": {"kind": "codex", "label": "Codex"},
                "executor": {"kind": "gemini", "label": "Gemini"},
                "task_code": serde_json::Value::Null,
                "started_at": "2026-04-01T10:05:00Z"
            })
            .to_string(),
        ),
        (
            "null_title",
            json!({
                "schema": MONITOR_META_SCHEMA, "run_id": rid, "mode": "worktree",
                "orchestrator": {"kind": "codex", "label": "Codex"},
                "executor": {"kind": "gemini", "label": "Gemini"},
                "task_title": serde_json::Value::Null,
                "started_at": "2026-04-01T10:05:00Z"
            })
            .to_string(),
        ),
        (
            "empty_code",
            json!({
                "schema": MONITOR_META_SCHEMA, "run_id": rid, "mode": "worktree",
                "orchestrator": {"kind": "codex", "label": "Codex"},
                "executor": {"kind": "gemini", "label": "Gemini"},
                "task_code": "",
                "started_at": "2026-04-01T10:05:00Z"
            })
            .to_string(),
        ),
        (
            "secret_code",
            json!({
                "schema": MONITOR_META_SCHEMA, "run_id": rid, "mode": "worktree",
                "orchestrator": {"kind": "codex", "label": "Codex"},
                "executor": {"kind": "gemini", "label": "Gemini"},
                "task_code": "sk-live-tamper999",
                "started_at": "2026-04-01T10:05:00Z"
            })
            .to_string(),
        ),
        (
            "uuid_title",
            json!({
                "schema": MONITOR_META_SCHEMA, "run_id": rid, "mode": "worktree",
                "orchestrator": {"kind": "codex", "label": "Codex"},
                "executor": {"kind": "gemini", "label": "Gemini"},
                "task_title": format!("会话 {ORIGIN_UUID}"),
                "started_at": "2026-04-01T10:05:00Z"
            })
            .to_string(),
        ),
        (
            "bidi_newline_title",
            json!({
                "schema": MONITOR_META_SCHEMA, "run_id": rid, "mode": "worktree",
                "orchestrator": {"kind": "codex", "label": "Codex"},
                "executor": {"kind": "gemini", "label": "Gemini"},
                "task_title": "注入\u{202E}\n恶意标题",
                "started_at": "2026-04-01T10:05:00Z"
            })
            .to_string(),
        ),
        (
            "path_title",
            json!({
                "schema": MONITOR_META_SCHEMA, "run_id": rid, "mode": "worktree",
                "orchestrator": {"kind": "codex", "label": "Codex"},
                "executor": {"kind": "gemini", "label": "Gemini"},
                "task_title": r"路径 C:\Users\Alice\secret.txt",
                "started_at": "2026-04-01T10:05:00Z"
            })
            .to_string(),
        ),
        (
            "oversized_title",
            json!({
                "schema": MONITOR_META_SCHEMA, "run_id": rid, "mode": "worktree",
                "orchestrator": {"kind": "codex", "label": "Codex"},
                "executor": {"kind": "gemini", "label": "Gemini"},
                "task_title": "超".repeat(121),
                "started_at": "2026-04-01T10:05:00Z"
            })
            .to_string(),
        ),
        (
            "duplicate_key",
            format!(
                r#"{{"schema":"{MONITOR_META_SCHEMA}","run_id":"{rid}","mode":"worktree","orchestrator":{{"kind":"codex","label":"Codex"}},"executor":{{"kind":"gemini","label":"Gemini"}},"task_code":"A-1","task_code":"A-2","started_at":"2026-04-01T10:05:00Z"}}"#
            ),
        ),
    ];

    for (case_name, raw_json) in malicious_metas {
        fs::write(&tamper_path, raw_json.as_bytes()).unwrap();
        let snap = query_monitor_snapshot(&store, DEFAULT_MONITOR_SNAPSHOT_LIMIT).unwrap();
        let run = snap
            .runs
            .iter()
            .find(|r| r.run_id == rid)
            .expect("formal run must remain visible");
        assert!(
            run.sidecar_degraded,
            "malicious meta case '{case_name}' must mark sidecar_degraded"
        );
        assert_eq!(run.formal_state, "awaiting_review", "case={case_name}");
        assert_eq!(
            run.display_status,
            DisplayStatus::AwaitingReview,
            "case={case_name}"
        );
        assert_eq!(
            run.delivery_outcome.as_deref(),
            Some("success"),
            "case={case_name}"
        );
        assert_eq!(run.task_code, None, "case={case_name}");
        assert_eq!(run.task_title, None, "case={case_name}");
        let serialized = serde_json::to_string(run).unwrap();
        assert!(!serialized.contains("sk-live-tamper999"));
        assert!(!serialized.contains(ORIGIN_UUID));
        assert!(!serialized.contains('\u{202E}'));
        assert!(!serialized.contains("secret.txt"));
    }

    // 3. Observation meta.json write failure MUST NOT block or fail formal worktree dispatch.
    let (_wt_fx, wt_store, wt_dir, runner, status_ref) =
        setup_linked_worktree_fixture("m38c-meta-fail");
    let origin = OriginBinding::resolve(Some(ORIGIN_UUID)).unwrap();
    let fail_run_id = RunId::new("m38c-meta-write-fail-01").unwrap();
    // Pre-create meta.json as a directory so write_monitor_meta_once fails cleanly.
    fs::create_dir_all(monitor_meta_path(&wt_store, &fail_run_id)).unwrap();

    let req = parse_worktree_request(
        json!({
            "worktree": wt_dir.to_str().unwrap(),
            "prompt": "Update lib.rs even when meta.json cannot be written",
            "allowed": ["src/lib.rs"],
            "timeout_secs": 120,
            "task_code": "TASK-042-META-FAIL",
            "task_title": "观测写入失败时正式交付不受影响"
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    let st_clone = Arc::clone(&status_ref);
    let report = execute_worktree_with_git_deps(
        &wt_store,
        &origin,
        fail_run_id.clone(),
        &req,
        MODEL,
        &runner,
        move |cwd, _, _| {
            fs::write(cwd.join("src").join("lib.rs"), "pub fn v() -> u32 { 9 }\n").unwrap();
            *st_clone.lock().unwrap() = b" M src/lib.rs\0".to_vec();
            Ok((valid_worktree_ndjson(cwd), 0))
        },
        |_| TransportObservation::CleanExit,
    )
    .expect("formal worktree dispatch must succeed despite meta.json write failure");
    assert_eq!(report.delivery_outcome, DeliveryOutcome::Success);
    assert!(report.notification_accepted());
    assert!(wait_until(Duration::from_secs(3), || {
        !monitor_alive_lock_path(&wt_store, &fail_run_id).exists()
    }));

    let snap_fail = query_monitor_snapshot(&wt_store, DEFAULT_MONITOR_SNAPSHOT_LIMIT).unwrap();
    let run_fail = snap_fail
        .runs
        .iter()
        .find(|r| r.run_id == fail_run_id.as_str())
        .unwrap();
    assert_eq!(run_fail.formal_state, "awaiting_review");
    assert_eq!(run_fail.display_status, DisplayStatus::AwaitingReview);
    assert!(run_fail.sidecar_degraded);
    assert_eq!(run_fail.task_code, None);
    assert_eq!(run_fail.task_title, None);
}

#[test]
fn m38c_monitor_session_and_web_snapshot_roundtrip_with_same_code_and_partial_fields() {
    let fx = ScopedDir::new("m38c-web-rt");
    let store = fx.path().join("store");
    fs::create_dir_all(&store).unwrap();

    let (r_both_1, _) = seed_sim_run_stage(
        &store,
        "m38c-web-both-1",
        SimulationScenario::Correct,
        "2026-04-01T12:00:00Z",
        "delivered",
    );
    let (r_both_2, _) = seed_sim_run_stage(
        &store,
        "m38c-web-both-2",
        SimulationScenario::Correct,
        "2026-04-01T12:01:00Z",
        "delivered",
    );
    let (r_code_only, _) = seed_sim_run_stage(
        &store,
        "m38c-web-code-only",
        SimulationScenario::Correct,
        "2026-04-01T12:02:00Z",
        "delivered",
    );
    let (r_title_only, _) = seed_sim_run_stage(
        &store,
        "m38c-web-title-only",
        SimulationScenario::Correct,
        "2026-04-01T12:03:00Z",
        "delivered",
    );
    let (r_none, _) = seed_sim_run_stage(
        &store,
        "m38c-web-none",
        SimulationScenario::Correct,
        "2026-04-01T12:04:00Z",
        "delivered",
    );

    let cases: [(&RunId, Option<&str>, Option<&str>); 5] = [
        (
            &r_both_1.run_id,
            Some("TASK-042-PTERN-M38C-METADATA-V1"),
            Some("补齐业务任务编号与标题元数据"),
        ),
        (
            &r_both_2.run_id,
            Some("TASK-042-PTERN-M38C-METADATA-V1"),
            Some("同编号独立运行二次派发"),
        ),
        (&r_code_only.run_id, Some("M38C_042.only"), None),
        (&r_title_only.run_id, None, Some("仅含中文单行标题")),
        (&r_none.run_id, None, None),
    ];

    for (rid, code, title) in cases {
        let active = Gate::new();
        let active_w = Arc::clone(&active);
        let meta = MonitorMeta::new(
            rid.clone(),
            "worktree",
            MonitorActor::sanitized("codex", "Codex", None),
            MonitorActor::sanitized("gemini", "Gemini", Some(MODEL)),
            Some("wt-linked".to_string()),
            Some(&["src/monitor.rs".to_string()]),
            Some(300),
            Timestamp::new("2026-04-01T12:00:00Z").unwrap(),
        )
        .with_task_metadata(code.map(str::to_string), title.map(str::to_string));
        let mut sess = MonitorSession::start_with_hooks(
            &store,
            meta,
            MonitorSessionConfig::default(),
            MonitorSessionHooks {
                on_active: Some(Box::new(move || active_w.open())),
                ..MonitorSessionHooks::default()
            },
        )
        .expect("start monitor session");
        let done = sess.completion_handle();
        assert!(active.wait_timeout(Duration::from_secs(5)));
        sess.finish(MonitorStage::FinishedSuccess);
        assert!(done.wait_timeout(Duration::from_secs(5)));
    }

    let server = MonitorWebServer::bind(
        MonitorStoreMode::Explicit(store.clone()),
        MonitorServerConfig::default(),
    )
    .expect("bind local web server")
    .spawn()
    .expect("spawn local web server");
    let (status_code, body) = http_get_local_snapshot(server.port());
    server.shutdown();
    server.join();
    assert_eq!(status_code, 200);

    let runs = body["snapshot"]["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 5);
    for (rid, expected_code, expected_title) in cases {
        let row = runs
            .iter()
            .find(|r| r["run_id"] == rid.as_str())
            .expect("run present in web snapshot");
        assert_eq!(row["sidecar_degraded"], false);
        match expected_code {
            Some(c) => assert_eq!(row["task_code"], c),
            None => assert!(row.get("task_code").is_none()),
        }
        match expected_title {
            Some(t) => assert_eq!(row["task_title"], t),
            None => assert!(row.get("task_title").is_none()),
        }
    }
}

#[test]
fn task_code_prefix_must_not_relax_shared_redaction() {
    use pairtern::monitor::{is_valid_task_code, is_valid_task_title, sanitize_event_summary};
    assert!(is_valid_task_code("TASK-042-PTERN-M38C-METADATA-V1"));
    assert!(!is_valid_task_code("TASK-042-sk-live-canarysecret999"));
    assert!(!is_valid_task_title("exampleghp_canarysecret999"));
    assert!(!sanitize_event_summary("exampleghp_canarysecret999").contains("canarysecret999"));
}

fn tree_digest_snapshot(root: &Path) -> std::collections::BTreeMap<String, String> {
    fn walk(base: &Path, dir: &Path, out: &mut std::collections::BTreeMap<String, String>) {
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() && !meta.file_type().is_symlink() {
                out.insert(rel, "dir".to_string());
                walk(base, &path, out);
            } else if meta.is_file() && !meta.file_type().is_symlink() {
                let bytes = fs::read(&path).unwrap();
                out.insert(rel, compute_sha256_digest(&bytes).as_str().to_string());
            } else {
                out.insert(rel, "special".to_string());
            }
        }
    }
    let mut map = std::collections::BTreeMap::new();
    walk(root, root, &mut map);
    map
}

fn seed_worktree_v2_run(
    store: &Path,
    run_id_str: &str,
    created_at: &str,
    file_count: usize,
    decision: Option<ResolutionDecision>,
    with_ack: bool,
) -> (RunRecord, DeliveryRecord, Option<ResolutionRecord>) {
    use pairtern::native::worktree::{
        CHECK_GIT_LINKED_EQUIVALENT, CHECK_UTF8_NONEMPTY_NO_NUL, CHECK_WORKTREE_STABLE,
        CheckSummary,
    };
    let run_id = RunId::new(run_id_str).unwrap();
    let prompt_secret = "RAW_PROMPT_CANARY_DO_NOT_LEAK_9981";
    let input_digest = compute_sha256_digest(prompt_secret.as_bytes());
    let run = seed_run_record(store, &run_id, TASK, input_digest, created_at);

    let mut changes = Vec::with_capacity(file_count);
    let mut allowed = Vec::with_capacity(file_count);
    for idx in 0..file_count {
        let p = format!("src/mod_{idx:03}.rs");
        let kind = if idx % 3 == 0 { "added" } else { "modified" };
        allowed.push(p.clone());
        changes.push(ChangedFileSummary {
            path: p,
            kind: kind.to_string(),
            before_sha256: (kind == "modified").then(|| {
                "sha256:1111111111111111111111111111111111111111111111111111111111111111"
                    .to_string()
            }),
            after_sha256: "sha256:2222222222222222222222222222222222222222222222222222222222222222"
                .to_string(),
        });
    }
    let ndjson = json!({
        "event": "result",
        "conversation_id": AGY_SESSION_UUID,
        "result": {
            "conversation_id": AGY_SESSION_UUID,
            "status": "SUCCESS",
            "response": "RAW_FINAL_ANSWER_CANARY_DO_NOT_LEAK_7744",
            "finished_reason": "stop"
        }
    })
    .to_string();
    let native_observation =
        extract_native_observation(&ndjson, StreamMetadataCounts::default(), 0);
    let wt_summary = WorktreeDeliverySummary {
        schema: WORKTREE_SUMMARY_SCHEMA_V2.to_string(),
        worktree: r"D:\private\linked-secret-worktree-path".to_string(),
        session: AGY_SESSION_UUID.to_string(),
        model: MODEL.to_string(),
        baseline_digest: "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            .to_string(),
        after_digest: "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            .to_string(),
        head_oid: Some(SAMPLE_HEAD_OID.to_string()),
        allowed: allowed.clone(),
        changes,
        checks: vec![
            CheckSummary {
                name: CHECK_UTF8_NONEMPTY_NO_NUL.to_string(),
                exit_code: 0,
                passed: true,
            },
            CheckSummary {
                name: CHECK_WORKTREE_STABLE.to_string(),
                exit_code: 0,
                passed: true,
            },
            CheckSummary {
                name: CHECK_GIT_LINKED_EQUIVALENT.to_string(),
                exit_code: 0,
                passed: true,
            },
            CheckSummary {
                name: "worker_self_reported_tests".to_string(),
                exit_code: 0,
                passed: true,
            },
        ],
        note: "RAW_SUMMARY_NOTE_CANARY_DO_NOT_LEAK".to_string(),
        native_observation,
    };

    let msg = MessageId::new("msg-wt-1").unwrap();
    let art = DeliveryArtifact {
        version: PROTOCOL_VERSION,
        run_id: run.run_id.clone(),
        task_id: run.task_id.clone(),
        origin_thread_id: run.origin_thread_id.clone(),
        message_id: msg.clone(),
        input_digest: run.input_digest.clone(),
        outcome: DeliveryOutcome::Success,
        scenario_label: "development".to_string(),
        produced_at: Timestamp::new(created_at).unwrap(),
        payload: ArtifactPayload::Development(Submission {
            prompt: prompt_secret.to_string(),
            proposal: Some(Proposal {
                text: serde_json::to_string(&wt_summary).unwrap(),
                model: MODEL.to_string(),
                total_tokens: Some(123),
            }),
            failure: None,
            failure_details: None,
        }),
    };
    let payload_digest = seed_artifact_file(store, &art);
    let del = DeliveryRecord {
        version: PROTOCOL_VERSION,
        run_id: run.run_id.clone(),
        task_id: run.task_id.clone(),
        origin_thread_id: run.origin_thread_id.clone(),
        input_digest: run.input_digest.clone(),
        message_id: msg,
        outcome: DeliveryOutcome::Success,
        payload_digest,
        delivered_at: Timestamp::new("2026-04-01T12:05:00Z").unwrap(),
    };
    fs::write(
        seed_run_dir(store, &run.run_id).join(DELIVERY_FILE),
        serde_json::to_vec_pretty(&del).unwrap(),
    )
    .unwrap();

    let meta = MonitorMeta::new(
        run.run_id.clone(),
        "worktree",
        MonitorActor::sanitized("codex", "Codex", Some("gpt-5")),
        MonitorActor::sanitized("gemini", "Gemini", Some(MODEL)),
        Some("wt-linked".to_string()),
        Some(&allowed),
        Some(900),
        Timestamp::new(created_at).unwrap(),
    )
    .with_task_metadata(
        Some("TASK-043-PTERN-M38C-DETAILS-V1".to_string()),
        Some("只读详情数据与可选展示正文".to_string()),
    );
    write_monitor_meta_once(store, &meta).unwrap();

    let res = decision.map(|dec| {
        let _claim = seed_claim_record(store, &del, "2026-04-01T12:06:00Z");
        let r = seed_resolution_record(
            store,
            &del,
            dec,
            "RAW_REVIEW_REASON_CANARY_DO_NOT_LEAK_5512",
            "RAW_REVIEW_EVIDENCE_CANARY_DO_NOT_LEAK_6613",
            "2026-04-01T12:07:00Z",
        );
        if with_ack {
            let _ack = seed_ack_record(store, &r, "2026-04-01T12:08:00Z");
        }
        r
    });
    (run, del, res)
}

fn write_display_json(
    store: &Path,
    run_id: &RunId,
    kind: pairtern::MonitorDisplayKind,
    val: &serde_json::Value,
) -> PathBuf {
    let path = pairtern::monitor_storage::monitor_display_path(store, run_id, kind);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, serde_json::to_vec_pretty(val).unwrap()).unwrap();
    path
}

fn formal_record_sha256(store: &Path, run_id: &RunId, file_name: &str) -> String {
    let p = store
        .join(STORE_DIR_NAME)
        .join(RUNS_DIR_NAME)
        .join(run_id.as_str())
        .join(file_name);
    compute_sha256_digest(&fs::read(p).unwrap())
        .as_str()
        .to_string()
}

#[test]
fn m38c_details_four_readonly_summaries_and_state_distinctions() {
    use pairtern::development::{FAILURE_DETAILS_SCHEMA, FailureDetails};
    use pairtern::monitor::{
        DisplayCopyState, MAX_DETAIL_FILES, MONITOR_DETAIL_SCHEMA, MonitorDetailContentType,
        MonitorDetailKind, MonitorDetailSource, query_monitor_run_detail_at,
    };

    let fx = ScopedDir::new("m38c-details-sum");
    let store = fx.path().join("store");
    fs::create_dir_all(&store).unwrap();

    // 1. Created run (not delivered yet) with > 8 allowed paths.
    let created_id = RunId::new("detail-created-01").unwrap();
    let _created_run = seed_run_record(
        &store,
        &created_id,
        TASK,
        compute_sha256_digest(b"RAW_PROMPT_CREATED_SECRET"),
        "2026-04-01T12:00:00Z",
    );
    let many_allowed: Vec<String> = (0..12).map(|i| format!("src/f{i}.rs")).collect();
    let meta_created = MonitorMeta::new(
        created_id.clone(),
        "worktree",
        MonitorActor::sanitized("codex", "Codex", Some("gpt-5")),
        MonitorActor::sanitized("gemini", "Gemini", Some(MODEL)),
        Some("wt-01".to_string()),
        Some(&many_allowed),
        Some(600),
        Timestamp::new("2026-04-01T12:00:01Z").unwrap(),
    )
    .with_task_metadata(
        Some("TASK-043-CREATED".to_string()),
        Some("运行中任务摘要测试".to_string()),
    );
    write_monitor_meta_once(&store, &meta_created).unwrap();

    // 2. Worktree v2 awaiting_review with MAX_DETAIL_FILES + 5 files (triggers truncation).
    let (wt_run, _wt_del, _) = seed_worktree_v2_run(
        &store,
        "detail-wt-trunc-01",
        "2026-04-01T12:01:00Z",
        MAX_DETAIL_FILES + 5,
        None,
        false,
    );

    // 3. Worktree v2 completed (accepted + ack).
    let (done_run, _, _) = seed_worktree_v2_run(
        &store,
        "detail-wt-done-01",
        "2026-04-01T12:02:00Z",
        3,
        Some(ResolutionDecision::Accepted),
        true,
    );

    // 4. Worktree v2 ack_pending (rejected, no ack).
    let (ack_run, _, _) = seed_worktree_v2_run(
        &store,
        "detail-wt-ack-01",
        "2026-04-01T12:03:00Z",
        2,
        Some(ResolutionDecision::Rejected),
        false,
    );

    // 5. Failed delivery (Development FailureDetails).
    let fail_id = RunId::new("detail-fail-01").unwrap();
    let fail_prompt = "RAW_FAIL_PROMPT_CANARY";
    let fail_run = seed_run_record(
        &store,
        &fail_id,
        TASK,
        compute_sha256_digest(fail_prompt.as_bytes()),
        "2026-04-01T12:04:00Z",
    );
    let fail_msg = MessageId::new("msg-fail-1").unwrap();
    let fail_art = DeliveryArtifact {
        version: PROTOCOL_VERSION,
        run_id: fail_run.run_id.clone(),
        task_id: fail_run.task_id.clone(),
        origin_thread_id: fail_run.origin_thread_id.clone(),
        message_id: fail_msg.clone(),
        input_digest: fail_run.input_digest.clone(),
        outcome: DeliveryOutcome::Failure,
        scenario_label: "development".to_string(),
        produced_at: Timestamp::new("2026-04-01T12:04:05Z").unwrap(),
        payload: ArtifactPayload::Development(Submission {
            prompt: fail_prompt.to_string(),
            proposal: None,
            failure: Some("out_of_scope_change".to_string()),
            failure_details: Some(FailureDetails {
                schema: FAILURE_DETAILS_SCHEMA.to_string(),
                stage: "scope_check".to_string(),
                validated_session: Some(AGY_SESSION_UUID.to_string()),
                offending_paths: vec!["Cargo.toml".to_string()],
                offending_paths_truncated: false,
                baseline_digest: None,
                observed_digest: None,
                incomplete: false,
                detail_code: Some("unapproved_path_changed".to_string()),
            }),
        }),
    };
    let fail_digest = seed_artifact_file(&store, &fail_art);
    let fail_del = DeliveryRecord {
        version: PROTOCOL_VERSION,
        run_id: fail_run.run_id.clone(),
        task_id: fail_run.task_id.clone(),
        origin_thread_id: fail_run.origin_thread_id.clone(),
        input_digest: fail_run.input_digest.clone(),
        message_id: fail_msg,
        outcome: DeliveryOutcome::Failure,
        payload_digest: fail_digest,
        delivered_at: Timestamp::new("2026-04-01T12:04:06Z").unwrap(),
    };
    fs::write(
        seed_run_dir(&store, &fail_id).join(DELIVERY_FILE),
        serde_json::to_vec_pretty(&fail_del).unwrap(),
    )
    .unwrap();

    // 6. Plain development proposal (non-worktree) -> files not_applicable, raw proposal never leaked.
    let prop_id = RunId::new("detail-prop-01").unwrap();
    let prop_prompt = "RAW_PROP_PROMPT_CANARY";
    let prop_run = seed_run_record(
        &store,
        &prop_id,
        TASK,
        compute_sha256_digest(prop_prompt.as_bytes()),
        "2026-04-01T12:05:00Z",
    );
    let prop_msg = MessageId::new("msg-prop-1").unwrap();
    let prop_art = DeliveryArtifact {
        version: PROTOCOL_VERSION,
        run_id: prop_run.run_id.clone(),
        task_id: prop_run.task_id.clone(),
        origin_thread_id: prop_run.origin_thread_id.clone(),
        message_id: prop_msg.clone(),
        input_digest: prop_run.input_digest.clone(),
        outcome: DeliveryOutcome::Success,
        scenario_label: "development".to_string(),
        produced_at: Timestamp::new("2026-04-01T12:05:05Z").unwrap(),
        payload: ArtifactPayload::Development(Submission {
            prompt: prop_prompt.to_string(),
            proposal: Some(Proposal {
                text: "RAW_PROPOSAL_BODY_CANARY_DO_NOT_LEAK".to_string(),
                model: MODEL.to_string(),
                total_tokens: Some(42),
            }),
            failure: None,
            failure_details: None,
        }),
    };
    let prop_digest = seed_artifact_file(&store, &prop_art);
    let _prop_del = DeliveryRecord {
        version: PROTOCOL_VERSION,
        run_id: prop_run.run_id.clone(),
        task_id: prop_run.task_id.clone(),
        origin_thread_id: prop_run.origin_thread_id.clone(),
        input_digest: prop_run.input_digest.clone(),
        message_id: prop_msg,
        outcome: DeliveryOutcome::Success,
        payload_digest: prop_digest,
        delivered_at: Timestamp::new("2026-04-01T12:05:06Z").unwrap(),
    };
    fs::write(
        seed_run_dir(&store, &prop_id).join(DELIVERY_FILE),
        serde_json::to_vec_pretty(&_prop_del).unwrap(),
    )
    .unwrap();

    // 7. Missing artifact & corrupt artifact runs.
    let (miss_run, _) = seed_sim_run_stage(
        &store,
        "detail-art-miss-01",
        SimulationScenario::Correct,
        "2026-04-01T12:06:00Z",
        "delivered",
    );
    fs::remove_file(artifact_path(&store, &miss_run.run_id)).unwrap();

    let (corrupt_art_run, _) = seed_sim_run_stage(
        &store,
        "detail-art-corrupt-01",
        SimulationScenario::Correct,
        "2026-04-01T12:07:00Z",
        "delivered",
    );
    fs::write(artifact_path(&store, &corrupt_art_run.run_id), b"{corrupt").unwrap();

    // 8. Inconsistent run (corrupt run.json).
    let bad_id = RunId::new("detail-inconsistent-01").unwrap();
    fs::write(seed_run_dir(&store, &bad_id).join(RUN_FILE), b"{broken").unwrap();

    // 9. Corrupt meta.json run.
    let (corrupt_meta_run, _) = seed_sim_run_stage(
        &store,
        "detail-meta-corrupt-01",
        SimulationScenario::Correct,
        "2026-04-01T12:08:00Z",
        "created",
    );
    let cm_path = monitor_meta_path(&store, &corrupt_meta_run.run_id);
    fs::create_dir_all(cm_path.parent().unwrap()).unwrap();
    fs::write(&cm_path, b"{not-json").unwrap();

    let before_tree = tree_digest_snapshot(&store);
    let now = 1_775_045_400u64;

    // Check 1: created run
    let t_created =
        query_monitor_run_detail_at(&store, &created_id, MonitorDetailKind::Task, now).unwrap();
    assert_eq!(t_created.schema, MONITOR_DETAIL_SCHEMA);
    assert_eq!(t_created.content_type, MonitorDetailContentType::Summary);
    assert_eq!(
        t_created.content_source,
        MonitorDetailSource::FormalAndMonitorMeta
    );
    assert_eq!(
        t_created.content_timestamp.as_deref(),
        Some("2026-04-01T12:00:01Z")
    );
    assert_eq!(t_created.display_copy.state, DisplayCopyState::Absent);
    assert!(t_created.full_text.is_none());
    let ts = t_created.task_summary.as_ref().unwrap();
    assert_eq!(ts.task_code.as_deref(), Some("TASK-043-CREATED"));
    assert_eq!(ts.task_title.as_deref(), Some("运行中任务摘要测试"));
    assert_eq!(ts.executor.as_ref().unwrap().model.as_deref(), Some(MODEL));
    assert_eq!(ts.timeout_secs, Some(600));
    assert_eq!(ts.allowed_count, Some(12));
    assert_eq!(ts.allowed_preview.len(), MAX_ALLOWED_PREVIEW);
    assert!(ts.allowed_truncated);

    for k in [
        MonitorDetailKind::Delivery,
        MonitorDetailKind::Files,
        MonitorDetailKind::Review,
    ] {
        let d = query_monitor_run_detail_at(&store, &created_id, k, now).unwrap();
        assert_eq!(d.content_type, MonitorDetailContentType::Unavailable);
        assert_eq!(d.state_code, "not_delivered");
        assert!(d.full_text.is_none());
    }

    // Check 2: worktree v2 truncation + delivery + review
    let d_wt =
        query_monitor_run_detail_at(&store, &wt_run.run_id, MonitorDetailKind::Delivery, now)
            .unwrap();
    assert_eq!(d_wt.content_type, MonitorDetailContentType::Summary);
    assert_eq!(d_wt.content_source, MonitorDetailSource::VerifiedArtifact);
    assert_eq!(d_wt.state_code, "delivery_succeeded");
    let ds = d_wt.delivery_summary.as_ref().unwrap();
    assert!(ds.verified);
    assert_eq!(ds.changed_file_count, Some(MAX_DETAIL_FILES + 5));
    assert!(ds.self_reported_tests_are_not_acceptance);
    // Worker self-reported test check MUST NOT be included in host_checks.
    assert!(
        ds.host_checks
            .iter()
            .all(|ck| ck.name != "worker_self_reported_tests")
    );
    assert_eq!(ds.host_checks.len(), 3);
    let d_wt_json = serde_json::to_string(&d_wt).unwrap();
    for canary in [
        "RAW_PROMPT_CANARY",
        "RAW_FINAL_ANSWER_CANARY",
        "RAW_SUMMARY_NOTE_CANARY",
        "linked-secret-worktree-path",
        ORIGIN_UUID,
        AGY_SESSION_UUID,
    ] {
        assert!(!d_wt_json.contains(canary), "leaked {canary}");
    }

    let f_wt =
        query_monitor_run_detail_at(&store, &wt_run.run_id, MonitorDetailKind::Files, now).unwrap();
    assert_eq!(f_wt.content_type, MonitorDetailContentType::Summary);
    assert_eq!(f_wt.content_source, MonitorDetailSource::VerifiedArtifact);
    assert_eq!(f_wt.state_code, "ready");
    assert!(!f_wt.display_copy.supported);
    let fs_sum = f_wt.files_summary.as_ref().unwrap();
    assert_eq!(fs_sum.total_files, MAX_DETAIL_FILES + 5);
    assert_eq!(fs_sum.shown_files, MAX_DETAIL_FILES);
    assert!(fs_sum.truncated);
    assert_eq!(fs_sum.omitted_files, 5);
    assert_eq!(fs_sum.max_files, MAX_DETAIL_FILES);
    assert_eq!(fs_sum.files[0].path, "src/mod_000.rs");
    assert_eq!(fs_sum.files[0].kind, "added");
    assert_eq!(fs_sum.files[1].kind, "modified");

    let r_wt = query_monitor_run_detail_at(&store, &wt_run.run_id, MonitorDetailKind::Review, now)
        .unwrap();
    assert_eq!(r_wt.content_type, MonitorDetailContentType::Summary);
    assert_eq!(r_wt.state_code, "not_reviewed");
    let rs_wt = r_wt.review_summary.as_ref().unwrap();
    assert!(!rs_wt.reviewed);
    assert!(rs_wt.resolution_decision.is_none());
    assert!(rs_wt.not_merged_by_default);
    assert!(rs_wt.self_reported_tests_are_not_acceptance);

    // Check 3 & 4: completed & ack_pending review boundaries + zero reason/evidence leak
    let r_done =
        query_monitor_run_detail_at(&store, &done_run.run_id, MonitorDetailKind::Review, now)
            .unwrap();
    assert_eq!(r_done.content_type, MonitorDetailContentType::Summary);
    assert_eq!(r_done.state_code, "completed");
    let rs_done = r_done.review_summary.as_ref().unwrap();
    assert!(rs_done.reviewed);
    assert_eq!(rs_done.resolution_decision.as_deref(), Some("accepted"));
    assert_eq!(rs_done.resolved_at.as_deref(), Some("2026-04-01T12:07:00Z"));
    assert_eq!(
        rs_done.acknowledged_at.as_deref(),
        Some("2026-04-01T12:08:00Z")
    );
    assert!(!rs_done.verify_ack_only);
    assert!(rs_done.not_merged_by_default);
    assert!(rs_done.merge_boundary_note.contains("NOT imply merged"));
    let r_done_json = serde_json::to_string(&r_done).unwrap();
    assert!(!r_done_json.contains("RAW_REVIEW_REASON_CANARY"));
    assert!(!r_done_json.contains("RAW_REVIEW_EVIDENCE_CANARY"));
    assert!(!r_done_json.contains(ORIGIN_UUID));

    let r_ack =
        query_monitor_run_detail_at(&store, &ack_run.run_id, MonitorDetailKind::Review, now)
            .unwrap();
    assert_eq!(r_ack.state_code, "ack_pending");
    let rs_ack = r_ack.review_summary.as_ref().unwrap();
    assert!(rs_ack.verify_ack_only);
    assert_eq!(rs_ack.resolution_decision.as_deref(), Some("rejected"));

    // Check 5: failed delivery
    let d_fail =
        query_monitor_run_detail_at(&store, &fail_id, MonitorDetailKind::Delivery, now).unwrap();
    assert_eq!(d_fail.content_type, MonitorDetailContentType::Summary);
    assert_eq!(d_fail.state_code, "delivery_failed");
    let ds_fail = d_fail.delivery_summary.as_ref().unwrap();
    assert_eq!(ds_fail.failure_stage.as_deref(), Some("scope_check"));
    assert_eq!(
        ds_fail.failure_code.as_deref(),
        Some("unapproved_path_changed")
    );
    assert!(
        !serde_json::to_string(&d_fail)
            .unwrap()
            .contains(AGY_SESSION_UUID)
    );
    assert!(
        !serde_json::to_string(&d_fail)
            .unwrap()
            .contains(fail_prompt)
    );

    let f_fail =
        query_monitor_run_detail_at(&store, &fail_id, MonitorDetailKind::Files, now).unwrap();
    assert_eq!(f_fail.content_type, MonitorDetailContentType::Unavailable);
    assert_eq!(f_fail.state_code, "delivery_failed");

    // Check 6: non-worktree proposal
    let d_prop =
        query_monitor_run_detail_at(&store, &prop_id, MonitorDetailKind::Delivery, now).unwrap();
    assert_eq!(d_prop.content_type, MonitorDetailContentType::Summary);
    assert_eq!(
        d_prop
            .delivery_summary
            .as_ref()
            .unwrap()
            .artifact_kind
            .as_deref(),
        Some("development_proposal")
    );
    let prop_json = serde_json::to_string(&d_prop).unwrap();
    assert!(!prop_json.contains("RAW_PROPOSAL_BODY_CANARY"));
    assert!(!prop_json.contains("RAW_PROP_PROMPT_CANARY"));

    let f_prop =
        query_monitor_run_detail_at(&store, &prop_id, MonitorDetailKind::Files, now).unwrap();
    assert_eq!(f_prop.content_type, MonitorDetailContentType::Unavailable);
    assert_eq!(f_prop.state_code, "not_applicable");

    // Check 7: missing vs corrupt artifact
    let d_miss =
        query_monitor_run_detail_at(&store, &miss_run.run_id, MonitorDetailKind::Delivery, now)
            .unwrap();
    assert_eq!(d_miss.content_type, MonitorDetailContentType::Unavailable);
    assert_eq!(d_miss.state_code, "artifact_missing");
    let f_miss =
        query_monitor_run_detail_at(&store, &miss_run.run_id, MonitorDetailKind::Files, now)
            .unwrap();
    assert_eq!(f_miss.state_code, "artifact_missing");

    let d_corr = query_monitor_run_detail_at(
        &store,
        &corrupt_art_run.run_id,
        MonitorDetailKind::Delivery,
        now,
    )
    .unwrap();
    assert_eq!(d_corr.content_type, MonitorDetailContentType::Unavailable);
    assert_eq!(d_corr.state_code, "artifact_corrupt");
    let f_corr = query_monitor_run_detail_at(
        &store,
        &corrupt_art_run.run_id,
        MonitorDetailKind::Files,
        now,
    )
    .unwrap();
    assert_eq!(f_corr.state_code, "artifact_corrupt");

    // Check 8: inconsistent run
    for k in [
        MonitorDetailKind::Task,
        MonitorDetailKind::Delivery,
        MonitorDetailKind::Files,
        MonitorDetailKind::Review,
    ] {
        let d = query_monitor_run_detail_at(&store, &bad_id, k, now).unwrap();
        assert_eq!(d.content_type, MonitorDetailContentType::Unavailable);
        assert_eq!(d.state_code, "inconsistent");
    }

    // Check 9: corrupt meta.json vs missing meta.json
    let t_cm = query_monitor_run_detail_at(
        &store,
        &corrupt_meta_run.run_id,
        MonitorDetailKind::Task,
        now,
    )
    .unwrap();
    assert_eq!(t_cm.content_type, MonitorDetailContentType::Summary);
    assert_eq!(t_cm.state_code, "metadata_corrupt");
    assert_eq!(
        t_cm.task_summary.as_ref().unwrap().metadata_status,
        "corrupt"
    );

    let t_mm = query_monitor_run_detail_at(&store, &prop_id, MonitorDetailKind::Task, now).unwrap();
    assert_eq!(t_mm.content_type, MonitorDetailContentType::Summary);
    assert_eq!(t_mm.state_code, "metadata_missing");
    assert_eq!(
        t_mm.task_summary.as_ref().unwrap().metadata_status,
        "missing"
    );

    // Strictly read-only: store tree digest unchanged.
    assert_eq!(tree_digest_snapshot(&store), before_tree);
}

#[test]
fn m38c_details_display_copy_binding_stage_isolation_tampering_and_fallback() {
    use pairtern::monitor::{
        DisplayCopyState, MAX_MONITOR_DISPLAY_LINES, MAX_MONITOR_DISPLAY_TEXT_BYTES,
        MONITOR_DISPLAY_AUTHORITY, MONITOR_DISPLAY_SCHEMA, MonitorDetailContentType,
        MonitorDetailKind, MonitorDetailSource, MonitorDisplayKind, query_monitor_run_detail_at,
    };
    use pairtern::monitor_storage::monitor_display_path;

    let fx = ScopedDir::new("m38c-display-copy");
    let store = fx.path().join("store");
    fs::create_dir_all(&store).unwrap();
    let now = 1_775_045_400u64;

    // 1. Valid bound display copies for task, delivery, and review on a completed run.
    let (done_run, done_del, done_res) = seed_worktree_v2_run(
        &store,
        "disp-valid-01",
        "2026-04-01T12:00:00Z",
        2,
        Some(ResolutionDecision::Accepted),
        true,
    );
    let done_res = done_res.unwrap();
    let run_sha = formal_record_sha256(&store, &done_run.run_id, RUN_FILE);
    let del_sha = formal_record_sha256(&store, &done_run.run_id, DELIVERY_FILE);
    let res_sha = formal_record_sha256(&store, &done_run.run_id, RESOLUTION_FILE);

    let task_doc = json!({
        "schema": MONITOR_DISPLAY_SCHEMA,
        "run_id": done_run.run_id.as_str(),
        "kind": "task",
        "authority": MONITOR_DISPLAY_AUTHORITY,
        "prepared_by": "Codex",
        "prepared_at": "2026-04-01T12:00:10Z",
        "binding": {
            "record_file": RUN_FILE,
            "record_sha256": run_sha,
            "task_id": done_run.task_id.as_str(),
            "input_digest": done_run.input_digest.as_str()
        },
        "text": "TASK-043-PTERN-M38C-DETAILS-V1\n任务说明：展示只读详情。\n范围：src/monitor.rs"
    });
    write_display_json(
        &store,
        &done_run.run_id,
        MonitorDisplayKind::Task,
        &task_doc,
    );

    let del_doc = json!({
        "schema": MONITOR_DISPLAY_SCHEMA,
        "run_id": done_run.run_id.as_str(),
        "kind": "delivery",
        "authority": MONITOR_DISPLAY_AUTHORITY,
        "prepared_by": "Codex",
        "prepared_at": "2026-04-01T12:05:10Z",
        "binding": {
            "record_file": DELIVERY_FILE,
            "record_sha256": del_sha,
            "task_id": done_del.task_id.as_str(),
            "input_digest": done_del.input_digest.as_str(),
            "message_id": done_del.message_id.as_str(),
            "payload_digest": done_del.payload_digest.as_str(),
            "delivery_outcome": "success"
        },
        "text": "交付说明：已完成两处修改并通过离线构建。\n注意：自报测试非验收。"
    });
    write_display_json(
        &store,
        &done_run.run_id,
        MonitorDisplayKind::Delivery,
        &del_doc,
    );

    let rev_doc = json!({
        "schema": MONITOR_DISPLAY_SCHEMA,
        "run_id": done_run.run_id.as_str(),
        "kind": "review",
        "authority": MONITOR_DISPLAY_AUTHORITY,
        "prepared_by": "Codex",
        "prepared_at": "2026-04-01T12:07:10Z",
        "binding": {
            "record_file": RESOLUTION_FILE,
            "record_sha256": res_sha,
            "task_id": done_res.task_id.as_str(),
            "input_digest": done_run.input_digest.as_str(),
            "message_id": done_res.message_id.as_str(),
            "payload_digest": done_res.payload_digest.as_str(),
            "delivery_outcome": "success",
            "resolution_decision": "accepted"
        },
        "text": "复核展示摘要：原会话已接受交付，当前仍未合并入主干。"
    });
    write_display_json(
        &store,
        &done_run.run_id,
        MonitorDisplayKind::Review,
        &rev_doc,
    );

    let before_valid = tree_digest_snapshot(&store);
    for (kind, expected_ts, expected_text, expected_rec) in [
        (
            MonitorDetailKind::Task,
            "2026-04-01T12:00:10Z",
            "TASK-043-PTERN-M38C-DETAILS-V1\n任务说明：展示只读详情。\n范围：src/monitor.rs",
            RUN_FILE,
        ),
        (
            MonitorDetailKind::Delivery,
            "2026-04-01T12:05:10Z",
            "交付说明：已完成两处修改并通过离线构建。\n注意：自报测试非验收。",
            DELIVERY_FILE,
        ),
        (
            MonitorDetailKind::Review,
            "2026-04-01T12:07:10Z",
            "复核展示摘要：原会话已接受交付，当前仍未合并入主干。",
            RESOLUTION_FILE,
        ),
    ] {
        let d = query_monitor_run_detail_at(&store, &done_run.run_id, kind, now).unwrap();
        assert_eq!(d.content_type, MonitorDetailContentType::FullText);
        assert_eq!(d.content_source, MonitorDetailSource::DisplayCopy);
        assert_eq!(d.content_timestamp.as_deref(), Some(expected_ts));
        assert_eq!(d.display_copy.state, DisplayCopyState::Loaded);
        assert!(d.display_copy.non_authoritative);
        assert_eq!(d.display_copy.binding_record.as_deref(), Some(expected_rec));
        assert_eq!(d.full_text.as_deref(), Some(expected_text));
    }
    assert_eq!(tree_digest_snapshot(&store), before_valid);

    // Ensure runs/<run_id>/ contains ONLY canonical files (never display files).
    let run_dir_names: Vec<String> = fs::read_dir(seed_run_dir(&store, &done_run.run_id))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(run_dir_names.iter().all(|n| !n.contains("display")));

    // 2. Stage isolation: pre-planted display_delivery.json & display_review.json must NOT show early.
    let early_id = RunId::new("disp-stage-early-01").unwrap();
    let early_run = seed_run_record(
        &store,
        &early_id,
        TASK,
        compute_sha256_digest(b"early-prompt"),
        "2026-04-01T12:10:00Z",
    );
    write_display_json(
        &store,
        &early_id,
        MonitorDisplayKind::Delivery,
        &json!({
            "schema": MONITOR_DISPLAY_SCHEMA,
            "run_id": early_id.as_str(),
            "kind": "delivery",
            "authority": MONITOR_DISPLAY_AUTHORITY,
            "prepared_by": "Codex",
            "prepared_at": "2026-04-01T12:10:05Z",
            "binding": {
                "record_file": DELIVERY_FILE,
                "record_sha256": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
                "task_id": early_run.task_id.as_str(),
                "input_digest": early_run.input_digest.as_str(),
                "message_id": "msg-early",
                "payload_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
                "delivery_outcome": "success"
            },
            "text": "PREPLANTED_DELIVERY_CANARY_MUST_NOT_SHOW"
        }),
    );
    let d_early =
        query_monitor_run_detail_at(&store, &early_id, MonitorDetailKind::Delivery, now).unwrap();
    assert_eq!(d_early.content_type, MonitorDetailContentType::Unavailable);
    assert_eq!(d_early.display_copy.state, DisplayCopyState::BlockedStage);
    assert!(d_early.full_text.is_none());
    assert!(
        !serde_json::to_string(&d_early)
            .unwrap()
            .contains("PREPLANTED_DELIVERY_CANARY")
    );

    // Pre-planted display_review.json during awaiting_review / review_claimed must NOT show!
    let (unrev_run, unrev_del, _) = seed_worktree_v2_run(
        &store,
        "disp-unreviewed-01",
        "2026-04-01T12:11:00Z",
        1,
        None,
        false,
    );
    write_display_json(
        &store,
        &unrev_run.run_id,
        MonitorDisplayKind::Review,
        &json!({
            "schema": MONITOR_DISPLAY_SCHEMA,
            "run_id": unrev_run.run_id.as_str(),
            "kind": "review",
            "authority": MONITOR_DISPLAY_AUTHORITY,
            "prepared_by": "Codex",
            "prepared_at": "2026-04-01T12:11:10Z",
            "binding": {
                "record_file": RESOLUTION_FILE,
                "record_sha256": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
                "task_id": unrev_del.task_id.as_str(),
                "input_digest": unrev_run.input_digest.as_str(),
                "message_id": unrev_del.message_id.as_str(),
                "payload_digest": unrev_del.payload_digest.as_str(),
                "delivery_outcome": "success",
                "resolution_decision": "accepted"
            },
            "text": "PREPLANTED_REVIEW_CANARY_MUST_NOT_SHOW"
        }),
    );
    let r_unrev =
        query_monitor_run_detail_at(&store, &unrev_run.run_id, MonitorDetailKind::Review, now)
            .unwrap();
    assert_eq!(r_unrev.content_type, MonitorDetailContentType::Summary);
    assert_eq!(r_unrev.display_copy.state, DisplayCopyState::BlockedStage);
    assert!(r_unrev.full_text.is_none());
    assert!(
        !serde_json::to_string(&r_unrev)
            .unwrap()
            .contains("PREPLANTED_REVIEW_CANARY")
    );

    // Delivery artifact tampered -> display_delivery.json MUST be blocked even if delivery.json sha matches!
    let (tampered_art_run, tampered_art_del, _) = seed_worktree_v2_run(
        &store,
        "disp-tampered-art-01",
        "2026-04-01T12:12:00Z",
        1,
        None,
        false,
    );
    let ta_del_sha = formal_record_sha256(&store, &tampered_art_run.run_id, DELIVERY_FILE);
    write_display_json(
        &store,
        &tampered_art_run.run_id,
        MonitorDisplayKind::Delivery,
        &json!({
            "schema": MONITOR_DISPLAY_SCHEMA,
            "run_id": tampered_art_run.run_id.as_str(),
            "kind": "delivery",
            "authority": MONITOR_DISPLAY_AUTHORITY,
            "prepared_by": "Codex",
            "prepared_at": "2026-04-01T12:12:10Z",
            "binding": {
                "record_file": DELIVERY_FILE,
                "record_sha256": ta_del_sha,
                "task_id": tampered_art_del.task_id.as_str(),
                "input_digest": tampered_art_del.input_digest.as_str(),
                "message_id": tampered_art_del.message_id.as_str(),
                "payload_digest": tampered_art_del.payload_digest.as_str(),
                "delivery_outcome": "success"
            },
            "text": "TAMPERED_ART_DISPLAY_CANARY"
        }),
    );
    fs::write(artifact_path(&store, &tampered_art_run.run_id), b"{corrupt").unwrap();
    let d_ta = query_monitor_run_detail_at(
        &store,
        &tampered_art_run.run_id,
        MonitorDetailKind::Delivery,
        now,
    )
    .unwrap();
    assert_eq!(d_ta.content_type, MonitorDetailContentType::Unavailable);
    assert_eq!(d_ta.state_code, "artifact_corrupt");
    assert_eq!(d_ta.display_copy.state, DisplayCopyState::BlockedStage);
    assert!(d_ta.full_text.is_none());
    assert!(
        !serde_json::to_string(&d_ta)
            .unwrap()
            .contains("TAMPERED_ART_DISPLAY_CANARY")
    );

    // 3. Comprehensive tampering & unsafe content fallback matrix on display_task.json.
    let task_path = monitor_display_path(&store, &done_run.run_id, MonitorDisplayKind::Task);
    let oversized_text = "a".repeat(MAX_MONITOR_DISPLAY_TEXT_BYTES + 16);
    let too_many_lines = vec!["line"; MAX_MONITOR_DISPLAY_LINES + 2].join("\n");
    let raw_cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "wrong_record_sha",
            serde_json::to_vec(&json!({
                "schema": MONITOR_DISPLAY_SCHEMA,
                "run_id": done_run.run_id.as_str(),
                "kind": "task",
                "authority": MONITOR_DISPLAY_AUTHORITY,
                "prepared_by": "Codex",
                "prepared_at": "2026-04-01T12:00:10Z",
                "binding": {
                    "record_file": RUN_FILE,
                    "record_sha256": "sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
                    "task_id": done_run.task_id.as_str(),
                    "input_digest": done_run.input_digest.as_str()
                },
                "text": "CANARY_BAD_SHA"
            }))
            .unwrap(),
        ),
        (
            "wrong_run_id",
            serde_json::to_vec(&json!({
                "schema": MONITOR_DISPLAY_SCHEMA,
                "run_id": "other-run-99",
                "kind": "task",
                "authority": MONITOR_DISPLAY_AUTHORITY,
                "prepared_by": "Codex",
                "prepared_at": "2026-04-01T12:00:10Z",
                "binding": {
                    "record_file": RUN_FILE,
                    "record_sha256": run_sha,
                    "task_id": done_run.task_id.as_str(),
                    "input_digest": done_run.input_digest.as_str()
                },
                "text": "CANARY_WRONG_RUN"
            }))
            .unwrap(),
        ),
        (
            "wrong_kind",
            serde_json::to_vec(&del_doc).unwrap(),
        ),
        (
            "wrong_authority",
            serde_json::to_vec(&json!({
                "schema": MONITOR_DISPLAY_SCHEMA,
                "run_id": done_run.run_id.as_str(),
                "kind": "task",
                "authority": "authoritative",
                "prepared_by": "Codex",
                "prepared_at": "2026-04-01T12:00:10Z",
                "binding": {
                    "record_file": RUN_FILE,
                    "record_sha256": run_sha,
                    "task_id": done_run.task_id.as_str(),
                    "input_digest": done_run.input_digest.as_str()
                },
                "text": "CANARY_BAD_AUTH"
            }))
            .unwrap(),
        ),
        (
            "unknown_field",
            serde_json::to_vec(&json!({
                "schema": MONITOR_DISPLAY_SCHEMA,
                "run_id": done_run.run_id.as_str(),
                "kind": "task",
                "authority": MONITOR_DISPLAY_AUTHORITY,
                "prepared_by": "Codex",
                "prepared_at": "2026-04-01T12:00:10Z",
                "binding": {
                    "record_file": RUN_FILE,
                    "record_sha256": run_sha,
                    "task_id": done_run.task_id.as_str(),
                    "input_digest": done_run.input_digest.as_str()
                },
                "text": "CANARY_UNKNOWN_FIELD",
                "extra": true
            }))
            .unwrap(),
        ),
        (
            "duplicate_key",
            format!(
                r#"{{"schema":"{MONITOR_DISPLAY_SCHEMA}","run_id":"{}","kind":"task","authority":"{MONITOR_DISPLAY_AUTHORITY}","prepared_by":"Codex","prepared_at":"2026-04-01T12:00:10Z","binding":{{"record_file":"run.json","record_sha256":"{run_sha}","task_id":"{}","input_digest":"{}"}},"text":"ok","text":"CANARY_DUP"}}"#,
                done_run.run_id.as_str(),
                done_run.task_id.as_str(),
                done_run.input_digest.as_str()
            )
            .into_bytes(),
        ),
        ("invalid_utf8", vec![0xFF, 0xFE, b'{', b'}']),
        (
            "utf8_bom",
            [b"\xEF\xBB\xBF".as_slice(), &serde_json::to_vec(&task_doc).unwrap()].concat(),
        ),
        (
            "nul_byte",
            [&serde_json::to_vec(&task_doc).unwrap()[..], b"\0"].concat(),
        ),
        (
            "oversized_file",
            vec![b' '; (pairtern::MAX_MONITOR_DISPLAY_BYTES + 128) as usize],
        ),
        (
            "oversized_text",
            serde_json::to_vec(&json!({
                "schema": MONITOR_DISPLAY_SCHEMA,
                "run_id": done_run.run_id.as_str(),
                "kind": "task",
                "authority": MONITOR_DISPLAY_AUTHORITY,
                "prepared_by": "Codex",
                "prepared_at": "2026-04-01T12:00:10Z",
                "binding": {
                    "record_file": RUN_FILE,
                    "record_sha256": run_sha,
                    "task_id": done_run.task_id.as_str(),
                    "input_digest": done_run.input_digest.as_str()
                },
                "text": oversized_text
            }))
            .unwrap(),
        ),
        (
            "too_many_lines",
            serde_json::to_vec(&json!({
                "schema": MONITOR_DISPLAY_SCHEMA,
                "run_id": done_run.run_id.as_str(),
                "kind": "task",
                "authority": MONITOR_DISPLAY_AUTHORITY,
                "prepared_by": "Codex",
                "prepared_at": "2026-04-01T12:00:10Z",
                "binding": {
                    "record_file": RUN_FILE,
                    "record_sha256": run_sha,
                    "task_id": done_run.task_id.as_str(),
                    "input_digest": done_run.input_digest.as_str()
                },
                "text": too_many_lines
            }))
            .unwrap(),
        ),
    ];

    for (name, bytes) in raw_cases {
        fs::write(&task_path, bytes).unwrap();
        let d = query_monitor_run_detail_at(&store, &done_run.run_id, MonitorDetailKind::Task, now)
            .unwrap();
        assert_eq!(
            d.content_type,
            MonitorDetailContentType::Summary,
            "case={name}"
        );
        assert_eq!(
            d.display_copy.state,
            DisplayCopyState::FallbackInvalid,
            "case={name}"
        );
        assert!(d.full_text.is_none(), "case={name}");
        assert!(d.display_copy.rejection_code.is_some(), "case={name}");
        assert!(
            !serde_json::to_string(&d).unwrap().contains("CANARY_"),
            "case={name} leaked canary"
        );
    }

    // Unsafe content matrix (control chars, bidi, secrets, JWT, UUID, paths).
    for (name, bad_text) in [
        ("crlf", "line1\r\nline2"),
        ("tab", "col1\tcol2"),
        ("ansi", "hello \x1b[31mred\x1b[0m"),
        ("bidi", "safe \u{202E}evil"),
        ("replacement_char", "bad \u{FFFD} char"),
        ("openai_key", "key sk-live-canarysecret999"),
        ("task_prefix_plus_sk", "TASK-043-sk-live-canarysecret999"),
        ("github_pat", "pat ghp_canarysecret999"),
        ("bearer", "Authorization Bearer canary999"),
        ("password", "password=canarysecret999"),
        (
            "jwt",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.signature123456",
        ),
        ("uuid", &format!("session {ORIGIN_UUID}")),
        ("codex_thread_env", "use CODEX_THREAD_ID here"),
        ("win_path", r"see C:\Users\alice\secret.txt"),
        ("posix_path", "read /etc/passwd now"),
        ("traversal_path", "open ../secret.txt"),
    ] {
        let mut doc = task_doc.clone();
        doc["text"] = json!(bad_text);
        fs::write(&task_path, serde_json::to_vec(&doc).unwrap()).unwrap();
        let d = query_monitor_run_detail_at(&store, &done_run.run_id, MonitorDetailKind::Task, now)
            .unwrap();
        assert_eq!(
            d.content_type,
            MonitorDetailContentType::Summary,
            "case={name}"
        );
        assert_eq!(
            d.display_copy.state,
            DisplayCopyState::FallbackInvalid,
            "case={name}"
        );
        assert_eq!(
            d.display_copy.rejection_code.as_deref(),
            Some("unsafe_content"),
            "case={name}"
        );
        assert!(d.full_text.is_none(), "case={name}");
        assert!(!serde_json::to_string(&d).unwrap().contains("canary"));
    }

    // 4. Junction / reparse point rejection on monitor run dir.
    let (junc_run, _, _) = seed_worktree_v2_run(
        &store,
        "disp-junc-01",
        "2026-04-01T12:15:00Z",
        1,
        None,
        false,
    );
    let target_dir = fx.path().join("junc-target");
    fs::create_dir_all(&target_dir).unwrap();
    let junc_sha = formal_record_sha256(&store, &junc_run.run_id, RUN_FILE);
    fs::write(
        target_dir.join(pairtern::monitor_storage::MONITOR_DISPLAY_TASK_FILE),
        serde_json::to_vec(&json!({
            "schema": MONITOR_DISPLAY_SCHEMA,
            "run_id": junc_run.run_id.as_str(),
            "kind": "task",
            "authority": MONITOR_DISPLAY_AUTHORITY,
            "prepared_by": "Codex",
            "prepared_at": "2026-04-01T12:15:10Z",
            "binding": {
                "record_file": RUN_FILE,
                "record_sha256": junc_sha,
                "task_id": junc_run.task_id.as_str(),
                "input_digest": junc_run.input_digest.as_str()
            },
            "text": "JUNCTION_CANARY_MUST_NOT_SHOW"
        }))
        .unwrap(),
    )
    .unwrap();
    let mon_dir = monitor_run_dir(&store, &junc_run.run_id);
    fs::remove_dir_all(&mon_dir).unwrap();
    let mk = Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            mon_dir.to_str().unwrap(),
            target_dir.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(mk.success());
    let d_junc =
        query_monitor_run_detail_at(&store, &junc_run.run_id, MonitorDetailKind::Task, now)
            .unwrap();
    assert_eq!(d_junc.content_type, MonitorDetailContentType::Summary);
    assert_eq!(d_junc.display_copy.state, DisplayCopyState::FallbackInvalid);
    assert_eq!(
        d_junc.display_copy.rejection_code.as_deref(),
        Some("unsafe_path")
    );
    assert!(d_junc.full_text.is_none());
    assert!(
        !serde_json::to_string(&d_junc)
            .unwrap()
            .contains("JUNCTION_CANARY")
    );
    let _ = fs::remove_dir(&mon_dir);
}
