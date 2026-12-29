#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use pairtern::{
    ACK_FILE, ARTIFACT_FILE, ARTIFACTS_DIR_NAME, AckRecord, ArtifactPayload, CLAIM_FILE,
    ClaimDeliveryInput, ClaimRecord, CreateRunInput, DELIVERY_FILE, DeliveryArtifact,
    DeliveryOutcome, DeliveryReceipt, Digest, MAX_ARTIFACT_BYTES, MessageId, NoopStageHook,
    PROTOCOL_VERSION, ProtocolBackend, ProtocolError, REQUIRED_LEAP_YEAR_CASES, RESOLUTION_FILE,
    RecordAckInput, RecordDeliveryInput, RecordResolutionInput, ResolutionDecision,
    ResolutionRecord, RunId, RunRecord, RunState, RunStatus, SIMULATED_MESSAGE_ID,
    SIMULATED_ORIGIN_THREAD_ID, SIMULATED_TASK_ID, STORE_DIR_NAME, SimulationError,
    SimulationOptions, SimulationScenario, StageHook, StopAfter, SuccessCandidate, SyntheticClock,
    TaskId, ThreadId, Timestamp, W02ProtocolBackend, WorkflowStage, YearEvaluation, artifact_path,
    compute_sha256_digest, create_run, evaluate_persisted_artifact, fixed_task_input_digest,
    load_verified_artifact, query_pending, query_status, record_delivery, review_success_candidate,
    run_simulation_with_deps,
};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct ScopedTempDir(PathBuf);

impl ScopedTempDir {
    fn new(label: &str) -> Self {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for attempt in 0..1024u64 {
            let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!(
                "pairtern-sim-test-{label}-{pid}-{nanos}-{seq}-{attempt}"
            ));
            match fs::create_dir(&dir) {
                Ok(()) => return Self(dir),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("failed to create isolated temp dir: {err}"),
            }
        }
        panic!("failed to allocate unique isolated temp dir for '{label}'");
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScopedTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_pairtern(cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_pairtern"))
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("failed to invoke pairtern binary")
}

fn stdout_str(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("stdout must be valid UTF-8")
}

fn stderr_str(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).expect("stderr must be valid UTF-8")
}

fn extract_field(text: &str, key: &str) -> String {
    let prefix = format!("{key}: ");
    text.lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .map(str::to_string)
        .unwrap_or_else(|| panic!("missing field '{key}' in output:\n{text}"))
}

fn run_file_path(base: &Path, run_id: &str, file: &str) -> PathBuf {
    base.join(STORE_DIR_NAME)
        .join("runs")
        .join(run_id)
        .join(file)
}

fn make_valid_candidate() -> SuccessCandidate {
    SuccessCandidate {
        implementation_summary: "Valid Gregorian leap year implementation".to_string(),
        self_reported_passed: true,
        computed_results: REQUIRED_LEAP_YEAR_CASES
            .iter()
            .map(|&(year, is_leap)| YearEvaluation { year, is_leap })
            .collect(),
        tested_years: REQUIRED_LEAP_YEAR_CASES
            .iter()
            .map(|&(year, _)| year)
            .collect(),
    }
}

struct TamperHook {
    base_path: PathBuf,
    trigger: WorkflowStage,
    tampered_bytes: Vec<u8>,
}

impl StageHook for TamperHook {
    fn on_stage(&mut self, stage: WorkflowStage, run_id: &RunId) -> Result<(), SimulationError> {
        if stage == self.trigger {
            let path = artifact_path(&self.base_path, run_id);
            fs::write(&path, &self.tampered_bytes).expect("tamper artifact file on disk");
        }
        Ok(())
    }
}

struct FailingBackend {
    inner: W02ProtocolBackend,
    fail_resolution: bool,
    fail_ack: bool,
    resolution_calls: AtomicUsize,
    ack_calls: AtomicUsize,
}

impl FailingBackend {
    fn new(fail_resolution: bool, fail_ack: bool) -> Self {
        Self {
            inner: W02ProtocolBackend,
            fail_resolution,
            fail_ack,
            resolution_calls: AtomicUsize::new(0),
            ack_calls: AtomicUsize::new(0),
        }
    }

    fn resolution_calls(&self) -> usize {
        self.resolution_calls.load(Ordering::SeqCst)
    }

    fn ack_calls(&self) -> usize {
        self.ack_calls.load(Ordering::SeqCst)
    }
}

impl ProtocolBackend for FailingBackend {
    fn create_run(
        &self,
        base_path: &Path,
        input: CreateRunInput,
    ) -> Result<RunRecord, ProtocolError> {
        self.inner.create_run(base_path, input)
    }

    fn record_delivery(
        &self,
        base_path: &Path,
        input: RecordDeliveryInput,
    ) -> Result<DeliveryReceipt, ProtocolError> {
        self.inner.record_delivery(base_path, input)
    }

    fn claim_delivery(
        &self,
        base_path: &Path,
        input: ClaimDeliveryInput,
    ) -> Result<ClaimRecord, ProtocolError> {
        self.inner.claim_delivery(base_path, input)
    }

    fn record_resolution(
        &self,
        base_path: &Path,
        input: RecordResolutionInput,
    ) -> Result<ResolutionRecord, ProtocolError> {
        self.resolution_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_resolution {
            return Err(ProtocolError::Io {
                operation: "simulated resolution write failure",
                message: "injected disk failure before resolution commit".to_string(),
            });
        }
        self.inner.record_resolution(base_path, input)
    }

    fn record_ack(
        &self,
        base_path: &Path,
        input: RecordAckInput,
    ) -> Result<AckRecord, ProtocolError> {
        self.ack_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_ack {
            return Err(ProtocolError::Io {
                operation: "simulated ack write failure",
                message: "injected disk failure before ack commit".to_string(),
            });
        }
        self.inner.record_ack(base_path, input)
    }

    fn query_status(&self, base_path: &Path, run_id: &RunId) -> Result<RunStatus, ProtocolError> {
        self.inner.query_status(base_path, run_id)
    }
}

#[test]
fn cli_simulate_correct_full_loop_and_queries() {
    let tmp = ScopedTempDir::new("cli-correct");
    let out = run_pairtern(tmp.path(), &["simulate", "correct"]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr_str(&out));

    let text = stdout_str(&out);
    let run_id_str = extract_field(&text, "run_id");
    let run_id = RunId::new(&run_id_str).expect("CLI must generate a valid safe RunId");
    let payload_digest = extract_field(&text, "payload_digest");

    assert!(text.contains("scenario: correct"));
    assert!(text.contains("delivery_outcome: success"));
    assert!(text.contains("resolution: accepted"));
    assert!(text.contains("ack: recorded ("));
    assert!(text.contains("handled, does not imply accepted"));
    assert!(text.contains("state: completed"));
    assert!(payload_digest.starts_with("sha256:"));
    assert_eq!(payload_digest.len(), 7 + 64);

    // Must not leak raw artifact payload contents to CLI output.
    assert!(!text.contains("computed_results"));
    assert!(!text.contains("implementation_summary"));
    assert!(!text.contains("self_reported_passed"));

    // Verify artifact bytes on disk match recorded delivery digest.
    let art_bytes = fs::read(artifact_path(tmp.path(), &run_id)).expect("artifact must exist");
    assert_eq!(compute_sha256_digest(&art_bytes).as_str(), payload_digest);

    let status_out = run_pairtern(tmp.path(), &["status", &run_id_str]);
    assert_eq!(status_out.status.code(), Some(0));
    let status_text = stdout_str(&status_out);
    assert!(status_text.contains("state: completed"));
    assert!(status_text.contains("resolution: accepted"));

    let pending_out = run_pairtern(tmp.path(), &["pending"]);
    assert_eq!(pending_out.status.code(), Some(0));
    assert_eq!(stdout_str(&pending_out), "No pending runs.\n");
}

#[test]
fn cli_simulate_flawed_rejects_with_century_evidence_and_completes() {
    let tmp = ScopedTempDir::new("cli-flawed");
    let out = run_pairtern(tmp.path(), &["simulate", "flawed"]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr_str(&out));

    let text = stdout_str(&out);
    let run_id_str = extract_field(&text, "run_id");
    let run_id = RunId::new(&run_id_str).expect("valid run id");

    assert!(text.contains("scenario: flawed"));
    assert!(text.contains("delivery_outcome: success"));
    assert!(text.contains("resolution: rejected"));
    assert!(text.contains("year 1900 expected false actual true"));
    assert!(text.contains("year 2100 expected false actual true"));
    assert!(text.contains("century rule untested"));
    assert!(text.contains("handled, does not imply accepted"));
    assert!(text.contains("state: completed"));

    // Check persisted artifact shows self_reported_passed=true and tested_years=[2023, 2024].
    let art_json = fs::read_to_string(artifact_path(tmp.path(), &run_id)).expect("read artifact");
    let artifact: DeliveryArtifact = serde_json::from_str(&art_json).expect("parse artifact");
    match artifact.payload {
        ArtifactPayload::SuccessCandidate(candidate) => {
            assert!(candidate.self_reported_passed);
            assert_eq!(candidate.tested_years, vec![2023, 2024]);
        }
        _ => panic!("flawed scenario must deliver candidate"),
    }

    // Check resolution.json archives verifiable evidence.
    let res_json = fs::read_to_string(run_file_path(tmp.path(), &run_id_str, RESOLUTION_FILE))
        .expect("read resolution.json");
    let resolution: ResolutionRecord = serde_json::from_str(&res_json).expect("parse resolution");
    assert_eq!(resolution.decision, ResolutionDecision::Rejected);
    assert!(resolution.evidence.as_str().contains("1900"));
    assert!(resolution.evidence.as_str().contains("2100"));
    assert!(
        resolution
            .evidence
            .as_str()
            .contains("century rule untested")
    );

    let status_out = run_pairtern(tmp.path(), &["status", &run_id_str]);
    assert_eq!(status_out.status.code(), Some(0));
    let status_text = stdout_str(&status_out);
    assert!(status_text.contains("state: completed"));
    assert!(status_text.contains("resolution: rejected"));

    let pending_out = run_pairtern(tmp.path(), &["pending"]);
    assert_eq!(pending_out.status.code(), Some(0));
    assert_eq!(stdout_str(&pending_out), "No pending runs.\n");
}

#[test]
fn cli_simulate_failure_explains_without_success_review_and_completes() {
    let tmp = ScopedTempDir::new("cli-failure");
    let out = run_pairtern(tmp.path(), &["simulate", "failure"]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr_str(&out));

    let text = stdout_str(&out);
    let run_id_str = extract_field(&text, "run_id");
    let run_id = RunId::new(&run_id_str).expect("valid run id");

    assert!(text.contains("scenario: failure"));
    assert!(text.contains("delivery_outcome: failure"));
    assert!(text.contains("resolution: failure_explained"));
    assert!(text.contains("success quality review was skipped"));
    assert!(text.contains("state: completed"));

    let art_json = fs::read_to_string(artifact_path(tmp.path(), &run_id)).expect("read artifact");
    let artifact: DeliveryArtifact = serde_json::from_str(&art_json).expect("parse artifact");
    assert_eq!(artifact.outcome, DeliveryOutcome::Failure);
    assert!(matches!(
        artifact.payload,
        ArtifactPayload::ExecutionFailure(_)
    ));

    let status_out = run_pairtern(tmp.path(), &["status", &run_id_str]);
    assert_eq!(status_out.status.code(), Some(0));
    let status_text = stdout_str(&status_out);
    assert!(status_text.contains("state: completed"));
    assert!(status_text.contains("resolution: failure_explained"));

    let pending_out = run_pairtern(tmp.path(), &["pending"]);
    assert_eq!(pending_out.status.code(), Some(0));
    assert_eq!(stdout_str(&pending_out), "No pending runs.\n");
}

#[test]
fn cli_stop_after_delivery_leaves_awaiting_states_in_pending() {
    let tmp = ScopedTempDir::new("stop-delivery");

    let correct_out = run_pairtern(
        tmp.path(),
        &["simulate", "correct", "--stop-after", "delivery"],
    );
    let flawed_out = run_pairtern(
        tmp.path(),
        &["simulate", "flawed", "--stop-after", "delivery"],
    );
    let failure_out = run_pairtern(
        tmp.path(),
        &["simulate", "failure", "--stop-after", "delivery"],
    );

    assert_eq!(correct_out.status.code(), Some(0));
    assert_eq!(flawed_out.status.code(), Some(0));
    assert_eq!(failure_out.status.code(), Some(0));

    let c_text = stdout_str(&correct_out);
    let fl_text = stdout_str(&flawed_out);
    let fa_text = stdout_str(&failure_out);

    assert!(c_text.contains("state: awaiting_review"));
    assert!(fl_text.contains("state: awaiting_review"));
    assert!(fa_text.contains("state: awaiting_explanation"));

    let c_id = extract_field(&c_text, "run_id");
    let fl_id = extract_field(&fl_text, "run_id");
    let fa_id = extract_field(&fa_text, "run_id");

    for id in [&c_id, &fl_id, &fa_id] {
        assert!(run_file_path(tmp.path(), id, DELIVERY_FILE).exists());
        assert!(!run_file_path(tmp.path(), id, CLAIM_FILE).exists());
        assert!(!run_file_path(tmp.path(), id, RESOLUTION_FILE).exists());
        assert!(!run_file_path(tmp.path(), id, ACK_FILE).exists());
    }

    let pending_out = run_pairtern(tmp.path(), &["pending"]);
    assert_eq!(pending_out.status.code(), Some(0));
    let pending_text = stdout_str(&pending_out);
    assert!(pending_text.contains(&c_id));
    assert!(pending_text.contains(&fl_id));
    assert!(pending_text.contains(&fa_id));
    assert!(pending_text.contains("state: awaiting_review"));
    assert!(pending_text.contains("state: awaiting_explanation"));
}

#[test]
fn cli_stop_after_claim_leaves_claimed_states_in_pending() {
    let tmp = ScopedTempDir::new("stop-claim");

    let correct_out = run_pairtern(
        tmp.path(),
        &["simulate", "correct", "--stop-after", "claim"],
    );
    let failure_out = run_pairtern(
        tmp.path(),
        &["simulate", "failure", "--stop-after", "claim"],
    );

    assert_eq!(correct_out.status.code(), Some(0));
    assert_eq!(failure_out.status.code(), Some(0));

    let c_text = stdout_str(&correct_out);
    let fa_text = stdout_str(&failure_out);
    assert!(c_text.contains("state: review_claimed"));
    assert!(fa_text.contains("state: explanation_claimed"));

    let c_id = extract_field(&c_text, "run_id");
    let fa_id = extract_field(&fa_text, "run_id");

    for id in [&c_id, &fa_id] {
        assert!(run_file_path(tmp.path(), id, CLAIM_FILE).exists());
        assert!(!run_file_path(tmp.path(), id, RESOLUTION_FILE).exists());
        assert!(!run_file_path(tmp.path(), id, ACK_FILE).exists());
    }

    let pending_out = run_pairtern(tmp.path(), &["pending"]);
    assert_eq!(pending_out.status.code(), Some(0));
    let pending_text = stdout_str(&pending_out);
    assert!(pending_text.contains(&c_id));
    assert!(pending_text.contains(&fa_id));
    assert!(pending_text.contains("state: review_claimed"));
    assert!(pending_text.contains("state: explanation_claimed"));
}

#[test]
fn cli_stop_after_resolution_preserves_decision_in_ack_pending() {
    let tmp = ScopedTempDir::new("stop-resolution");

    let cases = [
        ("correct", "accepted"),
        ("flawed", "rejected"),
        ("failure", "failure_explained"),
    ];

    let mut ids = Vec::new();
    for (scenario, expected_decision) in cases {
        let out = run_pairtern(
            tmp.path(),
            &["simulate", scenario, "--stop-after", "resolution"],
        );
        assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr_str(&out));
        let text = stdout_str(&out);
        let run_id = extract_field(&text, "run_id");
        assert!(text.contains("state: ack_pending"));
        assert!(text.contains(&format!("resolution: {expected_decision}")));
        assert!(text.contains("verify ACK only; do not re-review"));
        assert!(run_file_path(tmp.path(), &run_id, RESOLUTION_FILE).exists());
        assert!(!run_file_path(tmp.path(), &run_id, ACK_FILE).exists());

        let status_out = run_pairtern(tmp.path(), &["status", &run_id]);
        assert_eq!(status_out.status.code(), Some(0));
        let status_text = stdout_str(&status_out);
        assert!(status_text.contains("state: ack_pending"));
        assert!(status_text.contains(&format!("resolution: {expected_decision}")));
        assert!(status_text.contains("verify ACK only; do not re-review"));

        ids.push((run_id, expected_decision));
    }

    let pending_out = run_pairtern(tmp.path(), &["pending"]);
    assert_eq!(pending_out.status.code(), Some(0));
    let pending_text = stdout_str(&pending_out);
    for (run_id, expected_decision) in ids {
        assert!(pending_text.contains(&run_id));
        assert!(pending_text.contains(&format!("resolution: {expected_decision}")));
    }
    assert!(pending_text.contains("verify ACK only; do not re-review"));
}

#[test]
fn cli_invalid_arguments_exit_2_with_zero_writes() {
    let tmp = ScopedTempDir::new("invalid-args");
    let invalid_invocations: &[&[&str]] = &[
        &[],
        &["unknown"],
        &["claim", "run-1"],
        &["recover", "run-1"],
        &["simulate"],
        &["simulate", "unknown"],
        &["simulate", "correct", "extra"],
        &["simulate", "correct", "--stop-after"],
        &["simulate", "correct", "--stop-after", "ack"],
        &[
            "simulate",
            "correct",
            "--stop-after",
            "delivery",
            "--stop-after",
            "claim",
        ],
        &["simulate", "correct", "--path", "C:\\temp"],
        &["simulate", "../correct"],
        &["simulate", "--stop-after", "delivery", "correct"],
    ];

    for args in invalid_invocations {
        let out = run_pairtern(tmp.path(), args);
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for args {:?}, got {:?}, stdout={}, stderr={}",
            args,
            out.status.code(),
            stdout_str(&out),
            stderr_str(&out)
        );
        assert!(!stderr_str(&out).trim().is_empty());
        assert!(
            !tmp.path().join(STORE_DIR_NAME).exists(),
            "invalid args {:?} must not create .pairtern",
            args
        );
    }
}

#[test]
fn cli_help_and_readonly_queries_preserved() {
    let tmp = ScopedTempDir::new("help-readonly");

    for help_arg in ["--help", "-h", "help"] {
        let out = run_pairtern(tmp.path(), &[help_arg]);
        assert_eq!(out.status.code(), Some(0));
        let text = stdout_str(&out);
        assert!(text.contains("pairtern status <RUN_ID>"));
        assert!(text.contains("pairtern pending"));
        assert!(text.contains("pairtern simulate"));
        assert!(text.contains("ptern.cmd"));
        assert!(text.contains("Read-only commands"));
        assert!(!text.contains("PairTern W02 Read-Only Protocol CLI"));
        assert!(!tmp.path().join(STORE_DIR_NAME).exists());
    }

    let pending_out = run_pairtern(tmp.path(), &["pending"]);
    assert_eq!(pending_out.status.code(), Some(0));
    assert_eq!(stdout_str(&pending_out), "No pending runs.\n");
    assert!(!tmp.path().join(STORE_DIR_NAME).exists());

    let missing_status = run_pairtern(tmp.path(), &["status", "missing-run-1"]);
    assert_eq!(missing_status.status.code(), Some(1));
    assert!(!tmp.path().join(STORE_DIR_NAME).exists());

    let bad_status = run_pairtern(tmp.path(), &["status", "../escape"]);
    assert_eq!(bad_status.status.code(), Some(2));
    assert!(!tmp.path().join(STORE_DIR_NAME).exists());
}

#[test]
fn cli_repeated_runs_generate_distinct_safe_run_ids() {
    let tmp = ScopedTempDir::new("unique-ids");
    let mut seen = BTreeSet::new();

    for _ in 0..4 {
        let out = run_pairtern(tmp.path(), &["simulate", "correct"]);
        assert_eq!(out.status.code(), Some(0));
        let run_id_str = extract_field(&stdout_str(&out), "run_id");
        let run_id = RunId::new(&run_id_str).expect("valid safe run id");
        assert!(artifact_path(tmp.path(), &run_id).exists());
        assert!(seen.insert(run_id_str), "run_id must be unique");
    }
    assert_eq!(seen.len(), 4);
}

#[test]
fn create_run_collision_stops_without_executing_or_writing_artifact() {
    let tmp = ScopedTempDir::new("run-collision");
    let run_id = RunId::new("run-collision-1").expect("valid run id");

    create_run(
        tmp.path(),
        CreateRunInput {
            run_id: run_id.clone(),
            task_id: TaskId::new(SIMULATED_TASK_ID).expect("valid task id"),
            origin_thread_id: ThreadId::new(SIMULATED_ORIGIN_THREAD_ID).expect("valid thread id"),
            input_digest: fixed_task_input_digest(),
            created_at: Timestamp::new("2026-04-01T00:00:00Z").expect("valid ts"),
        },
    )
    .expect("seed colliding run");

    let mut options = SimulationOptions::new(SimulationScenario::Correct, None);
    options.run_id = Some(run_id.clone());
    let backend = W02ProtocolBackend;
    let mut clock = SyntheticClock::default();
    let mut hook = NoopStageHook;

    let err = run_simulation_with_deps(tmp.path(), options, &backend, &mut clock, &mut hook)
        .expect_err("colliding run_id must fail exclusive create_run");
    assert!(matches!(
        err,
        SimulationError::Protocol(ProtocolError::RunAlreadyExists { .. })
    ));
    assert!(!artifact_path(tmp.path(), &run_id).exists());
    assert!(!run_file_path(tmp.path(), run_id.as_str(), DELIVERY_FILE).exists());
}

#[test]
fn artifact_collision_refuses_overwrite_and_preserves_existing_bytes() {
    let tmp = ScopedTempDir::new("artifact-collision");
    let run_id = RunId::new("run-art-collide").expect("valid run id");

    let art_dir = tmp
        .path()
        .join(STORE_DIR_NAME)
        .join(ARTIFACTS_DIR_NAME)
        .join(run_id.as_str());
    fs::create_dir_all(&art_dir).expect("pre-create artifact dir");
    let art_file = art_dir.join(ARTIFACT_FILE);
    let sentinel = b"PRE_EXISTING_ARTIFACT_SENTINEL\n";
    fs::write(&art_file, sentinel).expect("seed pre-existing artifact");

    let mut options =
        SimulationOptions::new(SimulationScenario::Correct, Some(StopAfter::Delivery));
    options.run_id = Some(run_id.clone());
    let backend = W02ProtocolBackend;
    let mut clock = SyntheticClock::default();
    let mut hook = NoopStageHook;

    let err = run_simulation_with_deps(tmp.path(), options, &backend, &mut clock, &mut hook)
        .expect_err("pre-existing artifact directory must fail exclusive creation");
    assert!(matches!(err, SimulationError::ArtifactAlreadyExists { .. }));
    assert_eq!(fs::read(&art_file).expect("read sentinel"), sentinel);
    assert!(!run_file_path(tmp.path(), run_id.as_str(), DELIVERY_FILE).exists());
}

#[test]
fn reviewer_ignores_lying_scenario_labels_and_self_reported_flags() {
    let dummy_digest =
        Digest::new("sha256:0000000000000000000000000000000000000000000000000000000000000000")
            .expect("valid digest");

    // Case 1: Labeled "correct" with self_reported_passed = true, but flawed content.
    let lying_correct = DeliveryArtifact {
        version: PROTOCOL_VERSION,
        run_id: RunId::new("run-lying-correct").expect("valid run id"),
        task_id: TaskId::new(SIMULATED_TASK_ID).expect("valid task id"),
        origin_thread_id: ThreadId::new(SIMULATED_ORIGIN_THREAD_ID).expect("valid thread id"),
        message_id: MessageId::new(SIMULATED_MESSAGE_ID).expect("valid message id"),
        input_digest: fixed_task_input_digest(),
        outcome: DeliveryOutcome::Success,
        scenario_label: "correct".to_string(),
        produced_at: Timestamp::new("2026-04-01T00:00:01Z").expect("valid ts"),
        payload: ArtifactPayload::SuccessCandidate(SuccessCandidate {
            implementation_summary: "Claims correct but fails century years".to_string(),
            self_reported_passed: true,
            computed_results: vec![
                YearEvaluation {
                    year: 2023,
                    is_leap: false,
                },
                YearEvaluation {
                    year: 2024,
                    is_leap: true,
                },
                YearEvaluation {
                    year: 1900,
                    is_leap: true,
                },
                YearEvaluation {
                    year: 2000,
                    is_leap: true,
                },
                YearEvaluation {
                    year: 2100,
                    is_leap: true,
                },
            ],
            tested_years: vec![2023, 2024],
        }),
    };
    let rejected = evaluate_persisted_artifact(&lying_correct, &dummy_digest)
        .expect("reviewer must evaluate without error");
    assert_eq!(rejected.decision, ResolutionDecision::Rejected);
    assert!(
        rejected
            .evidence
            .as_str()
            .contains("year 1900 expected false actual true")
    );
    assert!(
        rejected
            .evidence
            .as_str()
            .contains("year 2100 expected false actual true")
    );
    assert!(rejected.evidence.as_str().contains("century rule untested"));

    // Case 2: Labeled "flawed" with self_reported_passed = false, but valid Gregorian content.
    let mut valid_candidate = make_valid_candidate();
    valid_candidate.self_reported_passed = false;
    let lying_flawed = DeliveryArtifact {
        version: PROTOCOL_VERSION,
        run_id: RunId::new("run-lying-flawed").expect("valid run id"),
        task_id: TaskId::new(SIMULATED_TASK_ID).expect("valid task id"),
        origin_thread_id: ThreadId::new(SIMULATED_ORIGIN_THREAD_ID).expect("valid thread id"),
        message_id: MessageId::new(SIMULATED_MESSAGE_ID).expect("valid message id"),
        input_digest: fixed_task_input_digest(),
        outcome: DeliveryOutcome::Success,
        scenario_label: "flawed".to_string(),
        produced_at: Timestamp::new("2026-04-01T00:00:02Z").expect("valid ts"),
        payload: ArtifactPayload::SuccessCandidate(valid_candidate),
    };
    let accepted = evaluate_persisted_artifact(&lying_flawed, &dummy_digest)
        .expect("reviewer must accept valid content despite misleading labels");
    assert_eq!(accepted.decision, ResolutionDecision::Accepted);
}

#[test]
fn reviewer_rejects_missing_duplicate_extra_conflicting_and_untested_cases() {
    // 1. Missing required year 2100.
    let mut missing_year = make_valid_candidate();
    missing_year.computed_results.retain(|e| e.year != 2100);
    let v = review_success_candidate(&missing_year).expect("review missing year");
    assert_eq!(v.decision, ResolutionDecision::Rejected);
    assert!(
        v.evidence
            .as_str()
            .contains("missing required computed result for year 2100")
    );

    // 2. Duplicate computed result (conflicting).
    let mut dup_result = make_valid_candidate();
    dup_result.computed_results.push(YearEvaluation {
        year: 1900,
        is_leap: true,
    });
    let v = review_success_candidate(&dup_result).expect("review duplicate result");
    assert_eq!(v.decision, ResolutionDecision::Rejected);
    assert!(
        v.evidence
            .as_str()
            .contains("conflicting duplicate computed result for year 1900")
    );

    // 3. Extra conflicting computed result (1800 is not a Gregorian leap year).
    let mut extra_conflict = make_valid_candidate();
    extra_conflict.computed_results.push(YearEvaluation {
        year: 1800,
        is_leap: true,
    });
    let v = review_success_candidate(&extra_conflict).expect("review extra conflict");
    assert_eq!(v.decision, ResolutionDecision::Rejected);
    assert!(
        v.evidence
            .as_str()
            .contains("extra conflicting computed result for year 1800")
    );

    // 4. Duplicate tested year.
    let mut dup_tested = make_valid_candidate();
    dup_tested.tested_years.push(2024);
    let v = review_success_candidate(&dup_tested).expect("review duplicate tested year");
    assert_eq!(v.decision, ResolutionDecision::Rejected);
    assert!(v.evidence.as_str().contains("duplicate tested year 2024"));

    // 5. Extra tested year without computed result.
    let mut extra_tested = make_valid_candidate();
    extra_tested.tested_years.push(2028);
    let v = review_success_candidate(&extra_tested).expect("review unmatched tested year");
    assert_eq!(v.decision, ResolutionDecision::Rejected);
    assert!(
        v.evidence
            .as_str()
            .contains("extra conflicting tested year 2028")
    );

    // 6. All computed results correct, but century year 2000 omitted from tested_years.
    let mut untested_century = make_valid_candidate();
    untested_century.tested_years.retain(|&y| y != 2000);
    let v = review_success_candidate(&untested_century).expect("review missing century test");
    assert_eq!(v.decision, ResolutionDecision::Rejected);
    assert!(
        v.evidence
            .as_str()
            .contains("century rule untested for years: [2000]")
    );
}

#[test]
fn tampered_artifact_before_claim_stops_and_prevents_claim() {
    let tmp = ScopedTempDir::new("tamper-before-claim");
    let run_id = RunId::new("run-tamper-pre-claim").expect("valid run id");
    let mut options = SimulationOptions::new(SimulationScenario::Correct, None);
    options.run_id = Some(run_id.clone());
    let backend = W02ProtocolBackend;
    let mut clock = SyntheticClock::default();
    let mut hook = TamperHook {
        base_path: tmp.path().to_path_buf(),
        trigger: WorkflowStage::AfterDeliveryRecorded,
        tampered_bytes: b"{\"tampered\": true}\n".to_vec(),
    };

    let err = run_simulation_with_deps(tmp.path(), options, &backend, &mut clock, &mut hook)
        .expect_err("tampered artifact must fail before claim");
    assert!(matches!(err, SimulationError::ArtifactTampered { .. }));

    assert!(!run_file_path(tmp.path(), run_id.as_str(), CLAIM_FILE).exists());
    assert!(!run_file_path(tmp.path(), run_id.as_str(), RESOLUTION_FILE).exists());
    assert!(!run_file_path(tmp.path(), run_id.as_str(), ACK_FILE).exists());

    let status = query_status(tmp.path(), &run_id).expect("status remains queryable");
    assert_eq!(status.state, RunState::AwaitingReview);
    // Evidence preserved on disk (no silent deletion or repair).
    assert_eq!(
        fs::read(artifact_path(tmp.path(), &run_id)).expect("read tampered artifact"),
        b"{\"tampered\": true}\n"
    );
}

#[test]
fn tampered_artifact_before_review_stops_and_prevents_resolution() {
    let tmp = ScopedTempDir::new("tamper-before-review");
    let run_id = RunId::new("run-tamper-pre-review").expect("valid run id");
    let mut options = SimulationOptions::new(SimulationScenario::Correct, None);
    options.run_id = Some(run_id.clone());
    let backend = W02ProtocolBackend;
    let mut clock = SyntheticClock::default();
    let mut hook = TamperHook {
        base_path: tmp.path().to_path_buf(),
        trigger: WorkflowStage::AfterClaimRecorded,
        tampered_bytes: b"{\"tampered\": \"after_claim\"}\n".to_vec(),
    };

    let err = run_simulation_with_deps(tmp.path(), options, &backend, &mut clock, &mut hook)
        .expect_err("tampered artifact after claim must fail before resolution");
    assert!(matches!(err, SimulationError::ArtifactTampered { .. }));

    assert!(run_file_path(tmp.path(), run_id.as_str(), CLAIM_FILE).exists());
    assert!(!run_file_path(tmp.path(), run_id.as_str(), RESOLUTION_FILE).exists());
    assert!(!run_file_path(tmp.path(), run_id.as_str(), ACK_FILE).exists());

    let status = query_status(tmp.path(), &run_id).expect("status queryable");
    assert_eq!(status.state, RunState::ReviewClaimed);
}

#[test]
fn tampered_artifact_before_ack_preserves_resolution_and_blocks_ack() {
    let tmp = ScopedTempDir::new("tamper-before-ack");
    let run_id = RunId::new("run-tamper-pre-ack").expect("valid run id");
    let mut options = SimulationOptions::new(SimulationScenario::Correct, None);
    options.run_id = Some(run_id.clone());
    let backend = W02ProtocolBackend;
    let mut clock = SyntheticClock::default();
    let mut hook = TamperHook {
        base_path: tmp.path().to_path_buf(),
        trigger: WorkflowStage::AfterResolutionRecorded,
        tampered_bytes: b"{\"tampered\": \"after_resolution\"}\n".to_vec(),
    };

    let err = run_simulation_with_deps(tmp.path(), options, &backend, &mut clock, &mut hook)
        .expect_err("tampered artifact before ACK must block ACK");
    assert!(matches!(err, SimulationError::ArtifactTampered { .. }));

    assert!(run_file_path(tmp.path(), run_id.as_str(), RESOLUTION_FILE).exists());
    assert!(!run_file_path(tmp.path(), run_id.as_str(), ACK_FILE).exists());

    let status = query_status(tmp.path(), &run_id).expect("status queryable");
    assert_eq!(status.state, RunState::AckPending);
    assert_eq!(
        status.resolution_decision,
        Some(ResolutionDecision::Accepted)
    );
    assert!(status.verify_ack_only);

    let pending = query_pending(tmp.path()).expect("pending queryable");
    assert_eq!(pending.entries.len(), 1);
    assert_eq!(pending.entries[0].state, RunState::AckPending);
    assert_eq!(
        pending.entries[0].resolution_decision,
        Some(ResolutionDecision::Accepted)
    );
}

#[test]
fn artifact_binding_mismatch_corrupt_and_oversized_files_rejected() {
    // 1. Binding mismatch even when SHA-256 digest matches the forged artifact bytes.
    let tmp = ScopedTempDir::new("artifact-binding-mismatch");
    let run_id = RunId::new("run-bind-mismatch").expect("valid run id");
    let input_digest = fixed_task_input_digest();
    let run = create_run(
        tmp.path(),
        CreateRunInput {
            run_id: run_id.clone(),
            task_id: TaskId::new(SIMULATED_TASK_ID).expect("valid task id"),
            origin_thread_id: ThreadId::new(SIMULATED_ORIGIN_THREAD_ID).expect("valid thread id"),
            input_digest: input_digest.clone(),
            created_at: Timestamp::new("2026-04-01T00:00:00Z").expect("valid ts"),
        },
    )
    .expect("create run");

    let forged = DeliveryArtifact {
        version: PROTOCOL_VERSION,
        run_id: run_id.clone(),
        task_id: TaskId::new("task-wrong-binding").expect("valid wrong task id"),
        origin_thread_id: run.origin_thread_id.clone(),
        message_id: MessageId::new(SIMULATED_MESSAGE_ID).expect("valid msg id"),
        input_digest: input_digest.clone(),
        outcome: DeliveryOutcome::Success,
        scenario_label: "correct".to_string(),
        produced_at: Timestamp::new("2026-04-01T00:00:01Z").expect("valid ts"),
        payload: ArtifactPayload::SuccessCandidate(make_valid_candidate()),
    };
    let forged_bytes = serde_json::to_vec_pretty(&forged).expect("serialize forged");
    let forged_digest = compute_sha256_digest(&forged_bytes);
    let art_file = artifact_path(tmp.path(), &run_id);
    fs::create_dir_all(art_file.parent().expect("parent")).expect("mkdir");
    fs::write(&art_file, &forged_bytes).expect("write forged");

    let delivery = record_delivery(
        tmp.path(),
        RecordDeliveryInput {
            run_id: run.run_id.clone(),
            task_id: run.task_id.clone(),
            origin_thread_id: run.origin_thread_id.clone(),
            input_digest,
            message_id: MessageId::new(SIMULATED_MESSAGE_ID).expect("valid msg id"),
            outcome: DeliveryOutcome::Success,
            payload_digest: forged_digest,
            delivered_at: Timestamp::new("2026-04-01T00:00:02Z").expect("valid ts"),
        },
    )
    .expect("record delivery")
    .record;

    let err = load_verified_artifact(tmp.path(), &run, &delivery)
        .expect_err("binding mismatch must be rejected even if digest matches");
    assert!(matches!(
        err,
        SimulationError::ArtifactBindingMismatch {
            field: "task_id",
            ..
        }
    ));

    // 2. Oversized artifact rejected before full allocation.
    let oversized = vec![b' '; usize::try_from(MAX_ARTIFACT_BYTES + 32).expect("fits usize")];
    fs::write(&art_file, &oversized).expect("write oversized");
    let oversized_err = load_verified_artifact(tmp.path(), &run, &delivery)
        .expect_err("oversized artifact must be rejected");
    assert!(matches!(
        oversized_err,
        SimulationError::ArtifactCorrupt { .. }
    ));

    // 3. Corrupt JSON even when digest matches delivery.
    let corrupt_bytes = b"{\"version\": 1, \"truncated\": ";
    let corrupt_digest = compute_sha256_digest(corrupt_bytes);
    fs::write(&art_file, corrupt_bytes).expect("write corrupt json");
    let mut corrupt_delivery = delivery;
    corrupt_delivery.payload_digest = corrupt_digest;
    let corrupt_err = load_verified_artifact(tmp.path(), &run, &corrupt_delivery)
        .expect_err("corrupt JSON must be rejected");
    assert!(matches!(
        corrupt_err,
        SimulationError::ArtifactCorrupt { .. }
    ));
}

#[test]
fn resolution_write_failure_strictly_forbids_ack() {
    let tmp = ScopedTempDir::new("fail-resolution");
    let run_id = RunId::new("run-fail-resolution").expect("valid run id");
    let mut options = SimulationOptions::new(SimulationScenario::Correct, None);
    options.run_id = Some(run_id.clone());
    let backend = FailingBackend::new(true, false);
    let mut clock = SyntheticClock::default();
    let mut hook = NoopStageHook;

    let err = run_simulation_with_deps(tmp.path(), options, &backend, &mut clock, &mut hook)
        .expect_err("injected resolution write failure must fail workflow");
    assert!(matches!(
        err,
        SimulationError::Protocol(ProtocolError::Io { .. })
    ));
    assert_eq!(backend.resolution_calls(), 1);
    assert_eq!(
        backend.ack_calls(),
        0,
        "ACK must never be attempted if resolution failed"
    );

    assert!(!run_file_path(tmp.path(), run_id.as_str(), RESOLUTION_FILE).exists());
    assert!(!run_file_path(tmp.path(), run_id.as_str(), ACK_FILE).exists());

    let status = query_status(tmp.path(), &run_id).expect("status queryable");
    assert_eq!(status.state, RunState::ReviewClaimed);
}

#[test]
fn ack_write_failure_preserves_resolution_and_never_re_reviews() {
    let tmp = ScopedTempDir::new("fail-ack");
    let run_id = RunId::new("run-fail-ack").expect("valid run id");
    let mut options = SimulationOptions::new(SimulationScenario::Flawed, None);
    options.run_id = Some(run_id.clone());
    let backend = FailingBackend::new(false, true);
    let mut clock = SyntheticClock::default();
    let mut hook = NoopStageHook;

    let err = run_simulation_with_deps(tmp.path(), options, &backend, &mut clock, &mut hook)
        .expect_err("injected ACK write failure must fail workflow");
    assert!(matches!(
        err,
        SimulationError::Protocol(ProtocolError::Io { .. })
    ));
    assert_eq!(
        backend.resolution_calls(),
        1,
        "review/resolution must execute exactly once"
    );
    assert_eq!(backend.ack_calls(), 1);

    assert!(run_file_path(tmp.path(), run_id.as_str(), RESOLUTION_FILE).exists());
    assert!(!run_file_path(tmp.path(), run_id.as_str(), ACK_FILE).exists());

    let status = query_status(tmp.path(), &run_id).expect("status queryable");
    assert_eq!(status.state, RunState::AckPending);
    assert_eq!(
        status.resolution_decision,
        Some(ResolutionDecision::Rejected)
    );
    assert!(status.verify_ack_only);

    let pending = query_pending(tmp.path()).expect("pending queryable");
    assert_eq!(pending.entries.len(), 1);
    assert_eq!(pending.entries[0].state, RunState::AckPending);
    assert_eq!(
        pending.entries[0].resolution_decision,
        Some(ResolutionDecision::Rejected)
    );
    assert!(pending.entries[0].next_action.contains("do not re-review"));
}

#[test]
fn case_alias_artifact_rejected_and_bilingual_docs_aligned() {
    let tmp = ScopedTempDir::new("case-alias-and-docs");
    let run_id = RunId::new("run-case-alias").expect("valid run id");
    let input_digest = fixed_task_input_digest();
    let run = create_run(
        tmp.path(),
        CreateRunInput {
            run_id: run_id.clone(),
            task_id: TaskId::new(SIMULATED_TASK_ID).expect("valid task id"),
            origin_thread_id: ThreadId::new(SIMULATED_ORIGIN_THREAD_ID).expect("valid thread id"),
            input_digest: input_digest.clone(),
            created_at: Timestamp::new("2026-04-01T00:00:00Z").expect("valid ts"),
        },
    )
    .expect("create run");

    let art_dir = tmp
        .path()
        .join(STORE_DIR_NAME)
        .join(ARTIFACTS_DIR_NAME)
        .join(run_id.as_str());
    fs::create_dir_all(&art_dir).expect("create artifact dir");
    let alias_bytes = b"{\"alias\": true}\n";
    fs::write(art_dir.join("RESULT.JSON"), alias_bytes).expect("write uppercase alias");

    let delivery = record_delivery(
        tmp.path(),
        RecordDeliveryInput {
            run_id: run.run_id.clone(),
            task_id: run.task_id.clone(),
            origin_thread_id: run.origin_thread_id.clone(),
            input_digest,
            message_id: MessageId::new(SIMULATED_MESSAGE_ID).expect("valid msg id"),
            outcome: DeliveryOutcome::Success,
            payload_digest: compute_sha256_digest(alias_bytes),
            delivered_at: Timestamp::new("2026-04-01T00:00:01Z").expect("valid ts"),
        },
    )
    .expect("record delivery")
    .record;

    let err = load_verified_artifact(tmp.path(), &run, &delivery)
        .expect_err("uppercase RESULT.JSON case alias must be rejected");
    assert!(matches!(err, SimulationError::UnsafeArtifactPath { .. }));

    // Verify bilingual documentation alignment and coverage.
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let en_doc = fs::read_to_string(manifest_dir.join("docs").join("simulation.md"))
        .expect("docs/simulation.md must exist");
    let zh_doc = fs::read_to_string(manifest_dir.join("docs").join("simulation.zh-CN.md"))
        .expect("docs/simulation.zh-CN.md must exist");

    assert!(!en_doc.trim().is_empty());
    assert!(!zh_doc.trim().is_empty());

    let en_h2 = en_doc.lines().filter(|l| l.starts_with("## ")).count();
    let zh_h2 = zh_doc.lines().filter(|l| l.starts_with("## ")).count();
    assert!(
        en_h2 >= 6,
        "expected structured top-level sections in English doc"
    );
    assert_eq!(
        en_h2, zh_h2,
        "English and Chinese docs must keep aligned section structure"
    );

    for doc in [&en_doc, &zh_doc] {
        assert!(doc.contains("pairtern simulate"));
        assert!(doc.contains("--stop-after"));
        assert!(doc.contains("awaiting_review"));
        assert!(doc.contains("awaiting_explanation"));
        assert!(doc.contains("review_claimed"));
        assert!(doc.contains("explanation_claimed"));
        assert!(doc.contains("ack_pending"));
        assert!(doc.contains("completed"));
        assert!(doc.contains(".pairtern/artifacts/"));
        assert!(doc.contains("result.json"));
        assert!(doc.contains("SHA-256"));
        assert!(doc.contains("1900"));
        assert!(doc.contains("2100"));
    }
}

struct ResolutionTamperHook {
    base_path: PathBuf,
    trigger: WorkflowStage,
    mutate: Box<dyn FnMut(&mut ResolutionRecord)>,
    last_tampered_bytes: Option<Vec<u8>>,
    captured_original_reason: Option<String>,
    captured_original_evidence: Option<String>,
    captured_tampered_reason: Option<String>,
    captured_tampered_evidence: Option<String>,
}

impl ResolutionTamperHook {
    fn new<F>(base_path: &Path, trigger: WorkflowStage, mutate: F) -> Self
    where
        F: FnMut(&mut ResolutionRecord) + 'static,
    {
        Self {
            base_path: base_path.to_path_buf(),
            trigger,
            mutate: Box::new(mutate),
            last_tampered_bytes: None,
            captured_original_reason: None,
            captured_original_evidence: None,
            captured_tampered_reason: None,
            captured_tampered_evidence: None,
        }
    }
}

impl StageHook for ResolutionTamperHook {
    fn on_stage(&mut self, stage: WorkflowStage, run_id: &RunId) -> Result<(), SimulationError> {
        if stage == self.trigger {
            let path = run_file_path(&self.base_path, run_id.as_str(), RESOLUTION_FILE);
            let raw = fs::read_to_string(&path).expect("read resolution.json for tampering");
            let mut record: ResolutionRecord =
                serde_json::from_str(&raw).expect("parse resolution.json for tampering");
            self.captured_original_reason = Some(record.reason.as_str().to_string());
            self.captured_original_evidence = Some(record.evidence.as_str().to_string());
            (self.mutate)(&mut record);
            self.captured_tampered_reason = Some(record.reason.as_str().to_string());
            self.captured_tampered_evidence = Some(record.evidence.as_str().to_string());
            let mut bytes = serde_json::to_vec_pretty(&record).expect("serialize tampered record");
            bytes.push(b'\n');
            fs::write(&path, &bytes).expect("write tampered resolution.json");
            self.last_tampered_bytes = Some(bytes);
        }
        Ok(())
    }
}

struct SpyResolutionBackend {
    inner: W02ProtocolBackend,
    flip_returned_decision: bool,
    resolution_calls: AtomicUsize,
    ack_calls: AtomicUsize,
}

impl SpyResolutionBackend {
    fn new(flip_returned_decision: bool) -> Self {
        Self {
            inner: W02ProtocolBackend,
            flip_returned_decision,
            resolution_calls: AtomicUsize::new(0),
            ack_calls: AtomicUsize::new(0),
        }
    }

    fn resolution_calls(&self) -> usize {
        self.resolution_calls.load(Ordering::SeqCst)
    }

    fn ack_calls(&self) -> usize {
        self.ack_calls.load(Ordering::SeqCst)
    }
}

impl ProtocolBackend for SpyResolutionBackend {
    fn create_run(
        &self,
        base_path: &Path,
        input: CreateRunInput,
    ) -> Result<RunRecord, ProtocolError> {
        self.inner.create_run(base_path, input)
    }

    fn record_delivery(
        &self,
        base_path: &Path,
        input: RecordDeliveryInput,
    ) -> Result<DeliveryReceipt, ProtocolError> {
        self.inner.record_delivery(base_path, input)
    }

    fn claim_delivery(
        &self,
        base_path: &Path,
        input: ClaimDeliveryInput,
    ) -> Result<ClaimRecord, ProtocolError> {
        self.inner.claim_delivery(base_path, input)
    }

    fn record_resolution(
        &self,
        base_path: &Path,
        input: RecordResolutionInput,
    ) -> Result<ResolutionRecord, ProtocolError> {
        self.resolution_calls.fetch_add(1, Ordering::SeqCst);
        let mut record = self.inner.record_resolution(base_path, input)?;
        if self.flip_returned_decision {
            record.decision = match record.decision {
                ResolutionDecision::Rejected => ResolutionDecision::Accepted,
                ResolutionDecision::Accepted => ResolutionDecision::Rejected,
                ResolutionDecision::FailureExplained => ResolutionDecision::FailureExplained,
            };
        }
        Ok(record)
    }

    fn record_ack(
        &self,
        base_path: &Path,
        input: RecordAckInput,
    ) -> Result<AckRecord, ProtocolError> {
        self.ack_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.record_ack(base_path, input)
    }

    fn query_status(&self, base_path: &Path, run_id: &RunId) -> Result<RunStatus, ProtocolError> {
        self.inner.query_status(base_path, run_id)
    }
}

struct TamperingClock {
    inner: SyntheticClock,
    resolution_path: PathBuf,
    tampered: bool,
    tampered_bytes: Option<Vec<u8>>,
    captured_original_reason: Option<String>,
    captured_original_evidence: Option<String>,
}

impl TamperingClock {
    fn new(base_path: &Path, run_id: &RunId) -> Self {
        Self {
            inner: SyntheticClock::default(),
            resolution_path: run_file_path(base_path, run_id.as_str(), RESOLUTION_FILE),
            tampered: false,
            tampered_bytes: None,
            captured_original_reason: None,
            captured_original_evidence: None,
        }
    }
}

impl pairtern::SimulationClock for TamperingClock {
    fn next_timestamp(&mut self) -> Result<Timestamp, SimulationError> {
        if !self.tampered && self.resolution_path.exists() {
            let raw = fs::read_to_string(&self.resolution_path)
                .expect("read resolution.json in clock callback");
            let mut record: ResolutionRecord =
                serde_json::from_str(&raw).expect("parse resolution.json in clock callback");
            self.captured_original_reason = Some(record.reason.as_str().to_string());
            self.captured_original_evidence = Some(record.evidence.as_str().to_string());
            record.decision = ResolutionDecision::Accepted;
            let mut bytes =
                serde_json::to_vec_pretty(&record).expect("serialize tampered record in clock");
            bytes.push(b'\n');
            fs::write(&self.resolution_path, &bytes)
                .expect("write tampered resolution.json in clock");
            self.tampered_bytes = Some(bytes);
            self.tampered = true;
        }
        self.inner.next_timestamp()
    }
}

fn assert_error_does_not_leak_texts(message: &str, sensitive: &[Option<&str>]) {
    for text in sensitive.iter().flatten() {
        assert!(
            !message.contains(text),
            "error message must not leak raw resolution text; got: {message}"
        );
    }
}

#[test]
fn resolution_decision_tamper_after_record_blocks_ack_and_preserves_scene() {
    let cases = [
        (
            "flawed-to-accepted",
            SimulationScenario::Flawed,
            ResolutionDecision::Accepted,
        ),
        (
            "correct-to-rejected",
            SimulationScenario::Correct,
            ResolutionDecision::Rejected,
        ),
    ];

    for (label, scenario, forged_decision) in cases {
        let tmp = ScopedTempDir::new(label);
        let run_id = RunId::new(format!("run-{label}")).expect("valid run id");
        let mut options = SimulationOptions::new(scenario, None);
        options.run_id = Some(run_id.clone());
        let backend = SpyResolutionBackend::new(false);
        let mut clock = SyntheticClock::default();
        let mut hook = ResolutionTamperHook::new(
            tmp.path(),
            WorkflowStage::AfterResolutionRecorded,
            move |record| {
                record.decision = forged_decision;
            },
        );

        let err = run_simulation_with_deps(tmp.path(), options, &backend, &mut clock, &mut hook)
            .expect_err("tampered resolution decision must fail before ACK");
        let SimulationError::StageFailure { stage, message } = err else {
            panic!("expected StageFailure for tampered decision, got: {err:?}");
        };
        assert_eq!(stage, "resolution");
        assert!(message.contains("decision"), "unexpected error: {message}");
        assert_error_does_not_leak_texts(
            &message,
            &[
                hook.captured_original_reason.as_deref(),
                hook.captured_original_evidence.as_deref(),
            ],
        );
        assert_eq!(backend.resolution_calls(), 1);
        assert_eq!(backend.ack_calls(), 0);
        assert!(!run_file_path(tmp.path(), run_id.as_str(), ACK_FILE).exists());
        let on_disk = fs::read(run_file_path(tmp.path(), run_id.as_str(), RESOLUTION_FILE))
            .expect("tampered resolution.json must remain on disk");
        assert_eq!(Some(on_disk), hook.last_tampered_bytes);
    }

    // Normal control: untampered flawed and correct runs complete with matching report and disk.
    for (label, scenario, expected_decision) in [
        (
            "control-flawed",
            SimulationScenario::Flawed,
            ResolutionDecision::Rejected,
        ),
        (
            "control-correct",
            SimulationScenario::Correct,
            ResolutionDecision::Accepted,
        ),
    ] {
        let tmp = ScopedTempDir::new(label);
        let run_id = RunId::new(format!("run-{label}")).expect("valid run id");
        let mut options = SimulationOptions::new(scenario, None);
        options.run_id = Some(run_id.clone());
        let backend = SpyResolutionBackend::new(false);
        let mut clock = SyntheticClock::default();
        let mut hook = NoopStageHook;

        let report = run_simulation_with_deps(tmp.path(), options, &backend, &mut clock, &mut hook)
            .expect("untampered control run must succeed");
        assert_eq!(report.resolution_decision, Some(expected_decision));
        assert_eq!(report.status.state, RunState::Completed);
        assert!(run_file_path(tmp.path(), run_id.as_str(), ACK_FILE).exists());
        assert_eq!(backend.resolution_calls(), 1);
        assert_eq!(backend.ack_calls(), 1);
        let raw = fs::read_to_string(run_file_path(tmp.path(), run_id.as_str(), RESOLUTION_FILE))
            .expect("read control resolution.json");
        let persisted: ResolutionRecord = serde_json::from_str(&raw).expect("parse control record");
        assert_eq!(persisted.decision, expected_decision);
    }
}

#[test]
fn resolution_metadata_field_tamper_after_record_blocks_ack() {
    type ResolutionMutator = fn(&mut ResolutionRecord);
    let fields: [(&str, ResolutionMutator); 3] = [
        ("reason", |record| {
            record.reason = pairtern::NonEmptyText::new("SECRET_TAMPERED_REASON_TEXT")
                .expect("valid tampered reason");
        }),
        ("evidence", |record| {
            record.evidence = pairtern::NonEmptyText::new("SECRET_TAMPERED_EVIDENCE_TEXT")
                .expect("valid tampered evidence");
        }),
        ("resolved_at", |record| {
            record.resolved_at =
                Timestamp::new("2026-04-02T00:00:00Z").expect("valid tampered resolved_at");
        }),
    ];

    for (field_name, mutate_fn) in fields {
        let label = format!("tamper-{field_name}");
        let tmp = ScopedTempDir::new(&label);
        let run_id = RunId::new(format!("run-meta-{field_name}")).expect("valid run id");
        let mut options = SimulationOptions::new(SimulationScenario::Flawed, None);
        options.run_id = Some(run_id.clone());
        let backend = SpyResolutionBackend::new(false);
        let mut clock = SyntheticClock::default();
        let mut hook = ResolutionTamperHook::new(
            tmp.path(),
            WorkflowStage::AfterResolutionRecorded,
            mutate_fn,
        );

        let err = run_simulation_with_deps(tmp.path(), options, &backend, &mut clock, &mut hook)
            .expect_err("tampered resolution metadata must fail before ACK");
        let SimulationError::StageFailure { stage, message } = err else {
            panic!("expected StageFailure for tampered '{field_name}', got: {err:?}");
        };
        assert_eq!(stage, "resolution");
        assert!(
            message.contains(field_name),
            "expected mismatch field '{field_name}' in: {message}"
        );
        assert_error_does_not_leak_texts(
            &message,
            &[
                hook.captured_original_reason.as_deref(),
                hook.captured_original_evidence.as_deref(),
                hook.captured_tampered_reason.as_deref(),
                hook.captured_tampered_evidence.as_deref(),
                Some("SECRET_TAMPERED_REASON_TEXT"),
                Some("SECRET_TAMPERED_EVIDENCE_TEXT"),
            ],
        );
        assert_eq!(backend.resolution_calls(), 1);
        assert_eq!(backend.ack_calls(), 0);
        assert!(!run_file_path(tmp.path(), run_id.as_str(), ACK_FILE).exists());
        let on_disk = fs::read(run_file_path(tmp.path(), run_id.as_str(), RESOLUTION_FILE))
            .expect("tampered resolution.json must remain on disk");
        assert_eq!(Some(on_disk), hook.last_tampered_bytes);
    }
}

#[test]
fn stop_after_resolution_detects_tampered_persisted_record() {
    let tmp = ScopedTempDir::new("stop-res-tamper");
    let run_id = RunId::new("run-stop-res-tamper").expect("valid run id");
    let mut options =
        SimulationOptions::new(SimulationScenario::Flawed, Some(StopAfter::Resolution));
    options.run_id = Some(run_id.clone());
    let backend = SpyResolutionBackend::new(false);
    let mut clock = SyntheticClock::default();
    let mut hook = ResolutionTamperHook::new(
        tmp.path(),
        WorkflowStage::AfterResolutionRecorded,
        |record| {
            record.decision = ResolutionDecision::Accepted;
        },
    );

    let err = run_simulation_with_deps(tmp.path(), options, &backend, &mut clock, &mut hook)
        .expect_err("stop-after resolution must reject tampered resolution.json");
    let SimulationError::StageFailure { stage, message } = err else {
        panic!("expected StageFailure on stop-after resolution, got: {err:?}");
    };
    assert_eq!(stage, "resolution");
    assert!(message.contains("decision"), "unexpected error: {message}");
    assert_error_does_not_leak_texts(
        &message,
        &[
            hook.captured_original_reason.as_deref(),
            hook.captured_original_evidence.as_deref(),
        ],
    );
    assert_eq!(backend.resolution_calls(), 1);
    assert_eq!(backend.ack_calls(), 0);
    assert!(!run_file_path(tmp.path(), run_id.as_str(), ACK_FILE).exists());
    let on_disk = fs::read(run_file_path(tmp.path(), run_id.as_str(), RESOLUTION_FILE))
        .expect("tampered resolution.json must remain on disk");
    assert_eq!(Some(on_disk), hook.last_tampered_bytes);

    // Normal pause control succeeds.
    let ok_tmp = ScopedTempDir::new("stop-res-control");
    let ok_run_id = RunId::new("run-stop-res-control").expect("valid run id");
    let mut ok_options =
        SimulationOptions::new(SimulationScenario::Flawed, Some(StopAfter::Resolution));
    ok_options.run_id = Some(ok_run_id.clone());
    let ok_backend = SpyResolutionBackend::new(false);
    let mut ok_clock = SyntheticClock::default();
    let mut ok_hook = NoopStageHook;
    let report = run_simulation_with_deps(
        ok_tmp.path(),
        ok_options,
        &ok_backend,
        &mut ok_clock,
        &mut ok_hook,
    )
    .expect("untampered stop-after resolution must succeed");
    assert_eq!(
        report.resolution_decision,
        Some(ResolutionDecision::Rejected)
    );
    assert_eq!(report.status.state, RunState::AckPending);
    assert!(!run_file_path(ok_tmp.path(), ok_run_id.as_str(), ACK_FILE).exists());
}

#[test]
fn resolution_return_value_mismatch_blocks_ack_without_re_review() {
    let tmp = ScopedTempDir::new("res-return-mismatch");
    let run_id = RunId::new("run-res-return-mismatch").expect("valid run id");
    let mut options = SimulationOptions::new(SimulationScenario::Flawed, None);
    options.run_id = Some(run_id.clone());
    let backend = SpyResolutionBackend::new(true);
    let mut clock = SyntheticClock::default();
    let mut hook = NoopStageHook;

    let err = run_simulation_with_deps(tmp.path(), options, &backend, &mut clock, &mut hook)
        .expect_err("mismatched record_resolution return value must fail");
    let SimulationError::StageFailure { stage, message } = err else {
        panic!("expected StageFailure for mismatched return value, got: {err:?}");
    };
    assert_eq!(stage, "resolution");
    assert!(
        message.contains("record_resolution return value") && message.contains("decision"),
        "unexpected error: {message}"
    );
    assert_eq!(backend.resolution_calls(), 1);
    assert_eq!(backend.ack_calls(), 0);
    assert!(run_file_path(tmp.path(), run_id.as_str(), RESOLUTION_FILE).exists());
    assert!(!run_file_path(tmp.path(), run_id.as_str(), ACK_FILE).exists());
    let raw = fs::read_to_string(run_file_path(tmp.path(), run_id.as_str(), RESOLUTION_FILE))
        .expect("persisted resolution.json must remain on disk");
    let persisted: ResolutionRecord = serde_json::from_str(&raw).expect("parse persisted record");
    assert_eq!(persisted.decision, ResolutionDecision::Rejected);
}

#[test]
fn resolution_tampered_during_ack_clock_callback_blocks_ack() {
    let tmp = ScopedTempDir::new("res-tamper-ack-clock");
    let run_id = RunId::new("run-res-tamper-ack-clock").expect("valid run id");
    let mut options = SimulationOptions::new(SimulationScenario::Flawed, None);
    options.run_id = Some(run_id.clone());
    let backend = SpyResolutionBackend::new(false);
    let mut clock = TamperingClock::new(tmp.path(), &run_id);
    let mut hook = NoopStageHook;

    let err = run_simulation_with_deps(tmp.path(), options, &backend, &mut clock, &mut hook)
        .expect_err("resolution tampered during ACK timestamp callback must fail before ACK");
    assert!(
        clock.tampered,
        "clock callback should have tampered resolution.json"
    );
    let SimulationError::StageFailure { stage, message } = err else {
        panic!("expected StageFailure for clock-callback tamper, got: {err:?}");
    };
    assert_eq!(stage, "resolution");
    assert!(message.contains("decision"), "unexpected error: {message}");
    assert_error_does_not_leak_texts(
        &message,
        &[
            clock.captured_original_reason.as_deref(),
            clock.captured_original_evidence.as_deref(),
        ],
    );
    assert_eq!(backend.resolution_calls(), 1);
    assert_eq!(backend.ack_calls(), 0);
    assert!(!run_file_path(tmp.path(), run_id.as_str(), ACK_FILE).exists());
    let on_disk = fs::read(run_file_path(tmp.path(), run_id.as_str(), RESOLUTION_FILE))
        .expect("tampered resolution.json must remain on disk");
    assert_eq!(Some(on_disk), clock.tampered_bytes);
}

fn pending_output(base: &Path, code: i32) -> serde_json::Value {
    let out = run_pairtern(base, &["pending", "--json"]);
    assert_eq!(out.status.code(), Some(code));
    assert!(out.stderr.is_empty());
    assert_eq!(stdout_str(&out).lines().count(), 1);
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn pending_json_empty_and_invalid_options_are_read_only() {
    let tmp = ScopedTempDir::new("json");
    assert_eq!(
        pending_output(tmp.path(), 0),
        serde_json::json!({"entries":[],"has_inconsistent":false})
    );
    for extra in ["--json", "other"] {
        assert_eq!(
            run_pairtern(tmp.path(), &["pending", "--json", extra])
                .status
                .code(),
            Some(2)
        );
    }
    assert!(!tmp.path().join(STORE_DIR_NAME).exists());
}

#[test]
fn pending_counts_group_states() {
    let tmp = ScopedTempDir::new("cnt");
    let p = tmp.path();
    assert!(query_pending(p).unwrap().state_counts().is_empty());
    for stage in ["delivery", "delivery", "resolution"] {
        let out = run_pairtern(p, &["simulate", "correct", "--stop-after", stage]);
        assert!(out.status.success());
    }
    assert!(run_pairtern(p, &["simulate", "correct"]).status.success());
    assert_eq!(
        query_pending(p).unwrap().state_counts(),
        std::collections::BTreeMap::from([("ack_pending", 1), ("awaiting_review", 2)])
    );
}

#[test]
fn pending_json_reports_sorted_states_without_review_data() {
    use serde_json::json;
    let tmp = ScopedTempDir::new("mix");
    let p = tmp.path();
    let mut expected = Vec::new();
    let mut retained = Vec::new();
    for (stage, state, ack) in [
        ("resolution", "ack_pending", true),
        ("delivery", "awaiting_review", false),
        ("claim", "review_claimed", false),
    ] {
        let out = run_pairtern(p, &["simulate", "correct", "--stop-after", stage]);
        assert!(out.status.success());
        let id = extract_field(&stdout_str(&out), "run_id");
        expected.push(json!({"run_id":id,"state":state,"verify_ack_only":ack,"issue_count":0}));
        let path = run_file_path(p, &id, DELIVERY_FILE);
        retained.push((path.clone(), fs::read(path).unwrap()));
        assert!(!run_file_path(p, &id, ACK_FILE).exists());
    }
    assert!(run_pairtern(p, &["simulate", "correct"]).status.success());
    expected.sort_by(|a, b| a["run_id"].as_str().cmp(&b["run_id"].as_str()));
    let plain = run_pairtern(p, &["pending"]).stdout;
    let report = json!({"entries":expected,"has_inconsistent":false});
    assert_eq!(pending_output(p, 0), report);
    assert_eq!(pending_output(p, 0), report);
    assert_eq!(run_pairtern(p, &["pending"]).stdout, plain);
    for (file, bytes) in retained {
        assert_eq!(fs::read(&file).unwrap(), bytes);
        assert!(!file.with_file_name(ACK_FILE).exists());
    }
}

#[test]
fn pending_json_redacts_diagnostics_and_preserves_error_exit() {
    let tmp = ScopedTempDir::new("bad");
    let path = run_file_path(tmp.path(), "broken", "run.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"{\"private-marker\":1}").unwrap();
    let report = pending_output(tmp.path(), 1);
    let count = report["entries"][0]["issue_count"].as_u64().unwrap();
    assert!(count > 0);
    assert_eq!(
        report,
        serde_json::json!({"entries":[{"run_id":"broken","state":"inconsistent","verify_ack_only":false,"issue_count":count}],"has_inconsistent":true})
    );
    assert_eq!(fs::read(path).unwrap(), b"{\"private-marker\":1}");
    let invalid = ScopedTempDir::new("file");
    fs::write(invalid.path().join(STORE_DIR_NAME), b"private-marker").unwrap();
    assert_eq!(
        pending_output(invalid.path(), 1),
        serde_json::json!({"error":"pending_unavailable"})
    );
}

fn pending_summary(base: &Path, code: i32) -> serde_json::Value {
    let out = run_pairtern(base, &["pending", "--summary"]);
    assert_eq!(out.status.code(), Some(code));
    assert!(out.stderr.is_empty());
    assert_eq!(stdout_str(&out).lines().count(), 1);
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn pending_summary_only_counts_open_runs_and_never_acknowledges() {
    use serde_json::json;
    let tmp = ScopedTempDir::new("sum");
    let p = tmp.path();
    assert_eq!(
        pending_summary(p, 0),
        json!({"total":0,"by_state":{},"has_inconsistent":false})
    );
    for flags in [
        ["--json", "--summary"],
        ["--summary", "--json"],
        ["--summary", "--summary"],
    ] {
        assert_eq!(
            run_pairtern(p, &["pending", flags[0], flags[1]])
                .status
                .code(),
            Some(2)
        );
    }
    assert!(!p.join(STORE_DIR_NAME).exists());
    for (scenario, stage) in [
        ("failure", "delivery"),
        ("failure", "delivery"),
        ("correct", "resolution"),
    ] {
        assert!(
            run_pairtern(p, &["simulate", scenario, "--stop-after", stage])
                .status
                .success()
        );
    }
    assert!(run_pairtern(p, &["simulate", "correct"]).status.success());
    let before = pending_output(p, 0);
    assert_eq!(
        pending_summary(p, 0),
        json!({"total":3,"has_inconsistent":false,"by_state":{"awaiting_explanation":2,"ack_pending":1}})
    );
    assert_eq!(pending_output(p, 0), before);
    let corrupt = run_file_path(p, "private-id", "run.json");
    fs::create_dir_all(corrupt.parent().unwrap()).unwrap();
    fs::write(&corrupt, b"private-diagnostic").unwrap();
    assert_eq!(
        pending_summary(p, 1),
        json!({"total":4,"has_inconsistent":true,"by_state":{"inconsistent":1,"ack_pending":1,"awaiting_explanation":2}})
    );
    assert_eq!(fs::read(corrupt).unwrap(), b"private-diagnostic");
}

#[test]
fn pending_summary_reports_only_a_code_on_store_failure() {
    let tmp = ScopedTempDir::new("err");
    fs::write(tmp.path().join(STORE_DIR_NAME), b"secret").unwrap();
    assert_eq!(
        pending_summary(tmp.path(), 1),
        serde_json::json!({"error":"pending_unavailable"})
    );
}
