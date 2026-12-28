use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use pairtern::{
    ACK_FILE, CLAIM_FILE, ClaimDeliveryInput, CreateRunInput, DELIVERY_FILE, DeliveryOutcome,
    DeliveryStatus, Digest, MessageId, NonEmptyText, ProtocolError, RESOLUTION_FILE, RUN_FILE,
    RecordAckInput, RecordDeliveryInput, RecordResolutionInput, ResolutionDecision, RunId,
    RunState, STORE_DIR_NAME, TaskId, ThreadId, Timestamp, claim_delivery, create_run,
    query_pending, query_status, record_ack, record_delivery, record_resolution,
};

static WORKSPACE_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestWorkspace {
    path: PathBuf,
    owned: bool,
    junctions: Vec<PathBuf>,
}

impl TestWorkspace {
    fn new(label: &str) -> Self {
        let pid = std::process::id();
        let base = std::env::temp_dir();
        for _ in 0..1024 {
            let seq = WORKSPACE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("pairtern-w02-{label}-{pid}-{seq}"));
            match Self::create_exclusive_at(dir) {
                Ok(ws) => return ws,
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("failed to create isolated temp workspace: {err}"),
            }
        }
        panic!("failed to allocate unique temp workspace directory for label '{label}'");
    }

    fn create_exclusive_at(dir: PathBuf) -> std::io::Result<Self> {
        fs::create_dir(&dir)?;
        Ok(Self {
            path: dir,
            owned: true,
            junctions: Vec::new(),
        })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    #[cfg(windows)]
    fn register_junction(&mut self, junction: PathBuf) {
        self.junctions.push(junction);
    }
}

impl Drop for TestWorkspace {
    fn drop(&mut self) {
        if !self.owned {
            return;
        }
        for junction in self.junctions.iter().rev() {
            let _ = fs::remove_dir(junction);
        }
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn run_cli(cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_pairtern"))
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("execute pairtern binary")
}

fn rid(s: &str) -> RunId {
    RunId::new(s).expect("valid run id")
}

fn tid(s: &str) -> TaskId {
    TaskId::new(s).expect("valid task id")
}

fn thread_id(s: &str) -> ThreadId {
    ThreadId::new(s).expect("valid thread id")
}

fn mid(s: &str) -> MessageId {
    MessageId::new(s).expect("valid message id")
}

fn dig(s: &str) -> Digest {
    Digest::new(s).expect("valid digest")
}

fn ts(s: &str) -> Timestamp {
    Timestamp::new(s).expect("valid timestamp")
}

fn txt(s: &str) -> NonEmptyText {
    NonEmptyText::new(s).expect("valid text")
}

fn seed_run(ws: &TestWorkspace, run: &str) {
    create_run(
        ws.path(),
        CreateRunInput {
            run_id: rid(run),
            task_id: tid("TASK-001"),
            origin_thread_id: thread_id("origin-thread-1"),
            input_digest: dig("sha256:input001"),
            created_at: ts("2026-04-01T10:00:00Z"),
        },
    )
    .expect("create run");
}

fn seed_delivery(ws: &TestWorkspace, run: &str, msg: &str, outcome: DeliveryOutcome) {
    record_delivery(
        ws.path(),
        RecordDeliveryInput {
            run_id: rid(run),
            task_id: tid("TASK-001"),
            origin_thread_id: thread_id("origin-thread-1"),
            input_digest: dig("sha256:input001"),
            message_id: mid(msg),
            outcome,
            payload_digest: dig("sha256:payload001"),
            delivered_at: ts("2026-04-01T10:05:00Z"),
        },
    )
    .expect("record delivery");
}

fn seed_claim(ws: &TestWorkspace, run: &str, msg: &str, outcome: DeliveryOutcome) {
    claim_delivery(
        ws.path(),
        ClaimDeliveryInput {
            run_id: rid(run),
            task_id: tid("TASK-001"),
            origin_thread_id: thread_id("origin-thread-1"),
            message_id: mid(msg),
            delivery_outcome: outcome,
            payload_digest: dig("sha256:payload001"),
            claimed_at: ts("2026-04-01T10:06:00Z"),
        },
    )
    .expect("claim delivery");
}

fn seed_resolution(
    ws: &TestWorkspace,
    run: &str,
    msg: &str,
    outcome: DeliveryOutcome,
    decision: ResolutionDecision,
) {
    record_resolution(
        ws.path(),
        RecordResolutionInput {
            run_id: rid(run),
            task_id: tid("TASK-001"),
            origin_thread_id: thread_id("origin-thread-1"),
            message_id: mid(msg),
            delivery_outcome: outcome,
            payload_digest: dig("sha256:payload001"),
            decision,
            reason: txt("SECRET_REASON_MUST_NOT_LEAK_IN_CLI"),
            evidence: txt("SECRET_EVIDENCE_MUST_NOT_LEAK_IN_CLI"),
            resolved_at: ts("2026-04-01T10:07:00Z"),
        },
    )
    .expect("record resolution");
}

fn seed_ack(ws: &TestWorkspace, run: &str, msg: &str, decision: ResolutionDecision) {
    record_ack(
        ws.path(),
        RecordAckInput {
            run_id: rid(run),
            task_id: tid("TASK-001"),
            origin_thread_id: thread_id("origin-thread-1"),
            message_id: mid(msg),
            payload_digest: dig("sha256:payload001"),
            resolution_decision: decision,
            resolved_at: ts("2026-04-01T10:07:00Z"),
            acknowledged_at: ts("2026-04-01T10:08:00Z"),
        },
    )
    .expect("record ack");
}

fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(base: &Path, current: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        let Ok(rd) = fs::read_dir(current) else {
            return;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .expect("relative path")
                .to_path_buf();
            let meta = fs::symlink_metadata(&path).expect("metadata");
            if meta.is_dir() {
                out.insert(rel, Vec::new());
                walk(base, &path, out);
            } else {
                let bytes = fs::read(&path).expect("read file");
                out.insert(rel, bytes);
            }
        }
    }
    let mut map = BTreeMap::new();
    walk(root, root, &mut map);
    map
}

#[test]
fn ac01_valid_roundtrip_and_cli() {
    let ws = TestWorkspace::new("ac01");
    seed_run(&ws, "run-001");

    let s1 = query_status(ws.path(), &rid("run-001")).expect("status created");
    assert_eq!(s1.state, RunState::Created);

    seed_delivery(&ws, "run-001", "msg-001", DeliveryOutcome::Success);
    let s2 = query_status(ws.path(), &rid("run-001")).expect("status awaiting_review");
    assert_eq!(s2.state, RunState::AwaitingReview);

    seed_claim(&ws, "run-001", "msg-001", DeliveryOutcome::Success);
    let s3 = query_status(ws.path(), &rid("run-001")).expect("status review_claimed");
    assert_eq!(s3.state, RunState::ReviewClaimed);

    seed_resolution(
        &ws,
        "run-001",
        "msg-001",
        DeliveryOutcome::Success,
        ResolutionDecision::Accepted,
    );
    let s4 = query_status(ws.path(), &rid("run-001")).expect("status ack_pending");
    assert_eq!(s4.state, RunState::AckPending);
    assert!(s4.verify_ack_only);
    assert_eq!(s4.resolution_decision, Some(ResolutionDecision::Accepted));

    seed_ack(&ws, "run-001", "msg-001", ResolutionDecision::Accepted);
    let s5 = query_status(ws.path(), &rid("run-001")).expect("status completed");
    assert_eq!(s5.state, RunState::Completed);
    assert_eq!(s5.resolution_decision, Some(ResolutionDecision::Accepted));
    assert!(s5.acknowledged_at.is_some());

    let cli_status = run_cli(ws.path(), &["status", "run-001"]);
    assert_eq!(cli_status.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&cli_status.stdout);
    assert!(stdout.contains("run_id: run-001"));
    assert!(stdout.contains("state: completed"));
    assert!(stdout.contains("resolution: accepted"));
    assert!(stdout.contains("handled, does not imply accepted"));
    assert!(!stdout.contains("SECRET_REASON_MUST_NOT_LEAK_IN_CLI"));
    assert!(!stdout.contains("SECRET_EVIDENCE_MUST_NOT_LEAK_IN_CLI"));

    let cli_pending = run_cli(ws.path(), &["pending"]);
    assert_eq!(cli_pending.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&cli_pending.stdout),
        "No pending runs.\n"
    );
}

#[test]
fn ac02_wrong_origin_thread_rejected() {
    let ws = TestWorkspace::new("ac02");
    seed_run(&ws, "run-002");

    let err = record_delivery(
        ws.path(),
        RecordDeliveryInput {
            run_id: rid("run-002"),
            task_id: tid("TASK-001"),
            origin_thread_id: thread_id("wrong-thread"),
            input_digest: dig("sha256:input001"),
            message_id: mid("msg-002"),
            outcome: DeliveryOutcome::Success,
            payload_digest: dig("sha256:payload001"),
            delivered_at: ts("2026-04-01T10:05:00Z"),
        },
    )
    .expect_err("wrong origin at delivery");
    assert!(matches!(err, ProtocolError::WrongOriginThread { .. }));

    seed_delivery(&ws, "run-002", "msg-002", DeliveryOutcome::Success);

    let err = claim_delivery(
        ws.path(),
        ClaimDeliveryInput {
            run_id: rid("run-002"),
            task_id: tid("TASK-001"),
            origin_thread_id: thread_id("wrong-thread"),
            message_id: mid("msg-002"),
            delivery_outcome: DeliveryOutcome::Success,
            payload_digest: dig("sha256:payload001"),
            claimed_at: ts("2026-04-01T10:06:00Z"),
        },
    )
    .expect_err("wrong origin at claim");
    assert!(matches!(err, ProtocolError::WrongOriginThread { .. }));

    seed_claim(&ws, "run-002", "msg-002", DeliveryOutcome::Success);

    let err = record_resolution(
        ws.path(),
        RecordResolutionInput {
            run_id: rid("run-002"),
            task_id: tid("TASK-001"),
            origin_thread_id: thread_id("wrong-thread"),
            message_id: mid("msg-002"),
            delivery_outcome: DeliveryOutcome::Success,
            payload_digest: dig("sha256:payload001"),
            decision: ResolutionDecision::Accepted,
            reason: txt("looks good"),
            evidence: txt("digest:sha256:payload001"),
            resolved_at: ts("2026-04-01T10:07:00Z"),
        },
    )
    .expect_err("wrong origin at resolution");
    assert!(matches!(err, ProtocolError::WrongOriginThread { .. }));

    seed_resolution(
        &ws,
        "run-002",
        "msg-002",
        DeliveryOutcome::Success,
        ResolutionDecision::Accepted,
    );

    let err = record_ack(
        ws.path(),
        RecordAckInput {
            run_id: rid("run-002"),
            task_id: tid("TASK-001"),
            origin_thread_id: thread_id("wrong-thread"),
            message_id: mid("msg-002"),
            payload_digest: dig("sha256:payload001"),
            resolution_decision: ResolutionDecision::Accepted,
            resolved_at: ts("2026-04-01T10:07:00Z"),
            acknowledged_at: ts("2026-04-01T10:08:00Z"),
        },
    )
    .expect_err("wrong origin at ack");
    assert!(matches!(err, ProtocolError::WrongOriginThread { .. }));

    let st = query_status(ws.path(), &rid("run-002")).expect("status still ack_pending");
    assert_eq!(st.state, RunState::AckPending);
}

#[test]
fn ac03_wrong_run_rejected() {
    let ws = TestWorkspace::new("ac03");
    seed_run(&ws, "run-a");
    seed_run(&ws, "run-b");
    seed_delivery(&ws, "run-a", "msg-a", DeliveryOutcome::Success);

    let err = record_delivery(
        ws.path(),
        RecordDeliveryInput {
            run_id: rid("run-missing"),
            task_id: tid("TASK-001"),
            origin_thread_id: thread_id("origin-thread-1"),
            input_digest: dig("sha256:input001"),
            message_id: mid("msg-x"),
            outcome: DeliveryOutcome::Success,
            payload_digest: dig("sha256:payload001"),
            delivered_at: ts("2026-04-01T10:05:00Z"),
        },
    )
    .expect_err("nonexistent run");
    assert!(matches!(err, ProtocolError::RunNotFound { .. }));

    let err = claim_delivery(
        ws.path(),
        ClaimDeliveryInput {
            run_id: rid("run-b"),
            task_id: tid("TASK-001"),
            origin_thread_id: thread_id("origin-thread-1"),
            message_id: mid("msg-a"),
            delivery_outcome: DeliveryOutcome::Success,
            payload_digest: dig("sha256:payload001"),
            claimed_at: ts("2026-04-01T10:06:00Z"),
        },
    )
    .expect_err("claim on wrong run without delivery");
    assert!(matches!(err, ProtocolError::InvalidOrder { .. }));

    seed_delivery(&ws, "run-b", "msg-b", DeliveryOutcome::Success);
    let err = claim_delivery(
        ws.path(),
        ClaimDeliveryInput {
            run_id: rid("run-b"),
            task_id: tid("TASK-001"),
            origin_thread_id: thread_id("origin-thread-1"),
            message_id: mid("msg-a"),
            delivery_outcome: DeliveryOutcome::Success,
            payload_digest: dig("sha256:payload001"),
            claimed_at: ts("2026-04-01T10:06:00Z"),
        },
    )
    .expect_err("cross-run message id rejected");
    assert!(matches!(
        err,
        ProtocolError::BindingMismatch {
            field: "message_id",
            ..
        }
    ));
}

#[test]
fn ac04_duplicate_delivery_idempotent() {
    let ws = TestWorkspace::new("ac04");
    seed_run(&ws, "run-004");

    let input = RecordDeliveryInput {
        run_id: rid("run-004"),
        task_id: tid("TASK-001"),
        origin_thread_id: thread_id("origin-thread-1"),
        input_digest: dig("sha256:input001"),
        message_id: mid("msg-004"),
        outcome: DeliveryOutcome::Success,
        payload_digest: dig("sha256:payload004"),
        delivered_at: ts("2026-04-01T10:05:00Z"),
    };

    let first = record_delivery(ws.path(), input.clone()).expect("first delivery");
    assert_eq!(first.status, DeliveryStatus::Recorded);

    let delivery_path = ws
        .path()
        .join(STORE_DIR_NAME)
        .join("runs")
        .join("run-004")
        .join(DELIVERY_FILE);
    let bytes_before = fs::read(&delivery_path).expect("read delivery.json");

    let second = record_delivery(ws.path(), input).expect("identical replay");
    assert_eq!(second.status, DeliveryStatus::DuplicateIdempotent);
    assert_eq!(first.record, second.record);
    assert_eq!(
        bytes_before,
        fs::read(&delivery_path).expect("re-read delivery.json")
    );
}

#[test]
fn ac05_conflicting_duplicate_and_second_logical_delivery_rejected() {
    let ws = TestWorkspace::new("ac05");
    seed_run(&ws, "run-005");
    seed_delivery(&ws, "run-005", "msg-005", DeliveryOutcome::Success);

    let delivery_path = ws
        .path()
        .join(STORE_DIR_NAME)
        .join("runs")
        .join("run-005")
        .join(DELIVERY_FILE);
    let bytes_before = fs::read(&delivery_path).expect("read delivery.json");

    let err_digest = record_delivery(
        ws.path(),
        RecordDeliveryInput {
            run_id: rid("run-005"),
            task_id: tid("TASK-001"),
            origin_thread_id: thread_id("origin-thread-1"),
            input_digest: dig("sha256:input001"),
            message_id: mid("msg-005"),
            outcome: DeliveryOutcome::Success,
            payload_digest: dig("sha256:DIFFERENT"),
            delivered_at: ts("2026-04-01T10:05:00Z"),
        },
    )
    .expect_err("conflicting payload digest");
    assert!(matches!(
        err_digest,
        ProtocolError::ConflictingDuplicateDelivery { .. }
    ));

    let err_outcome = record_delivery(
        ws.path(),
        RecordDeliveryInput {
            run_id: rid("run-005"),
            task_id: tid("TASK-001"),
            origin_thread_id: thread_id("origin-thread-1"),
            input_digest: dig("sha256:input001"),
            message_id: mid("msg-005"),
            outcome: DeliveryOutcome::Failure,
            payload_digest: dig("sha256:payload001"),
            delivered_at: ts("2026-04-01T10:05:00Z"),
        },
    )
    .expect_err("conflicting outcome");
    assert!(matches!(
        err_outcome,
        ProtocolError::ConflictingDuplicateDelivery { .. }
    ));

    let err_second = record_delivery(
        ws.path(),
        RecordDeliveryInput {
            run_id: rid("run-005"),
            task_id: tid("TASK-001"),
            origin_thread_id: thread_id("origin-thread-1"),
            input_digest: dig("sha256:input001"),
            message_id: mid("msg-005-second"),
            outcome: DeliveryOutcome::Success,
            payload_digest: dig("sha256:payload001"),
            delivered_at: ts("2026-04-01T10:05:00Z"),
        },
    )
    .expect_err("second logical delivery");
    assert!(matches!(
        err_second,
        ProtocolError::SecondLogicalDelivery { .. }
    ));

    assert_eq!(
        bytes_before,
        fs::read(&delivery_path).expect("unchanged delivery.json")
    );
}

#[test]
fn ac06_and_ac07_first_claim_succeeds_repeat_claim_rejected() {
    let ws = TestWorkspace::new("ac06_07");
    seed_run(&ws, "run-006");
    seed_delivery(&ws, "run-006", "msg-006", DeliveryOutcome::Success);

    let claim = claim_delivery(
        ws.path(),
        ClaimDeliveryInput {
            run_id: rid("run-006"),
            task_id: tid("TASK-001"),
            origin_thread_id: thread_id("origin-thread-1"),
            message_id: mid("msg-006"),
            delivery_outcome: DeliveryOutcome::Success,
            payload_digest: dig("sha256:payload001"),
            claimed_at: ts("2026-04-01T10:06:00Z"),
        },
    )
    .expect("first claim succeeds");
    assert_eq!(claim.message_id, mid("msg-006"));

    let claim_path = ws
        .path()
        .join(STORE_DIR_NAME)
        .join("runs")
        .join("run-006")
        .join(CLAIM_FILE);
    let claim_bytes = fs::read(&claim_path).expect("read claim.json");

    // Independent call simulating post-restart duplicate claim attempt.
    let repeat_err = claim_delivery(
        ws.path(),
        ClaimDeliveryInput {
            run_id: rid("run-006"),
            task_id: tid("TASK-001"),
            origin_thread_id: thread_id("origin-thread-1"),
            message_id: mid("msg-006"),
            delivery_outcome: DeliveryOutcome::Success,
            payload_digest: dig("sha256:payload001"),
            claimed_at: ts("2026-04-01T10:06:30Z"),
        },
    )
    .expect_err("repeat claim must fail");
    assert!(matches!(repeat_err, ProtocolError::AlreadyClaimed { .. }));
    assert_eq!(
        claim_bytes,
        fs::read(&claim_path).expect("claim.json unchanged")
    );
}

#[test]
fn ac08_synchronized_competing_claims_exactly_one_winner() {
    let ws = TestWorkspace::new("ac08");
    seed_run(&ws, "run-008");
    seed_delivery(&ws, "run-008", "msg-008", DeliveryOutcome::Success);

    let contenders = 8;
    let barrier = Arc::new(Barrier::new(contenders));
    let base = ws.path().to_path_buf();

    let mut handles = Vec::with_capacity(contenders);
    for idx in 0..contenders {
        let b = Arc::clone(&barrier);
        let dir = base.clone();
        handles.push(thread::spawn(move || {
            let claimed_at = ts(&format!("2026-04-01T10:06:0{idx}Z"));
            b.wait();
            claim_delivery(
                &dir,
                ClaimDeliveryInput {
                    run_id: rid("run-008"),
                    task_id: tid("TASK-001"),
                    origin_thread_id: thread_id("origin-thread-1"),
                    message_id: mid("msg-008"),
                    delivery_outcome: DeliveryOutcome::Success,
                    payload_digest: dig("sha256:payload001"),
                    claimed_at,
                },
            )
        }));
    }

    let mut winners = 0usize;
    let mut already_claimed = 0usize;
    for handle in handles {
        match handle.join().expect("join contender") {
            Ok(_) => winners += 1,
            Err(ProtocolError::AlreadyClaimed { .. }) => already_claimed += 1,
            Err(other) => panic!("unexpected error from competing claim: {other}"),
        }
    }

    assert_eq!(winners, 1, "exactly one claimant must win");
    assert_eq!(already_claimed, contenders - 1);

    let status = query_status(ws.path(), &rid("run-008")).expect("healthy claimed state");
    assert_eq!(status.state, RunState::ReviewClaimed);
}

#[test]
fn ac09_and_ac10_claimed_and_failed_remain_pending() {
    let ws = TestWorkspace::new("ac09_10");

    seed_run(&ws, "run-review-claimed");
    seed_delivery(&ws, "run-review-claimed", "msg-1", DeliveryOutcome::Success);
    seed_claim(&ws, "run-review-claimed", "msg-1", DeliveryOutcome::Success);

    seed_run(&ws, "run-fail-await");
    seed_delivery(&ws, "run-fail-await", "msg-2", DeliveryOutcome::Failure);

    seed_run(&ws, "run-fail-claimed");
    seed_delivery(&ws, "run-fail-claimed", "msg-3", DeliveryOutcome::Failure);
    seed_claim(&ws, "run-fail-claimed", "msg-3", DeliveryOutcome::Failure);

    let pending = query_pending(ws.path()).expect("query pending");
    assert!(!pending.has_inconsistent);
    assert_eq!(pending.entries.len(), 3);
    assert_eq!(pending.entries[0].run_key, "run-fail-await");
    assert_eq!(pending.entries[0].state, RunState::AwaitingExplanation);
    assert_eq!(pending.entries[1].run_key, "run-fail-claimed");
    assert_eq!(pending.entries[1].state, RunState::ExplanationClaimed);
    assert_eq!(pending.entries[2].run_key, "run-review-claimed");
    assert_eq!(pending.entries[2].state, RunState::ReviewClaimed);

    let cli = run_cli(ws.path(), &["pending"]);
    assert_eq!(cli.status.code(), Some(0));
    let out = String::from_utf8_lossy(&cli.stdout);
    assert!(out.contains("run-fail-await"));
    assert!(out.contains("awaiting_explanation"));
    assert!(out.contains("run-fail-claimed"));
    assert!(out.contains("explanation_claimed"));
    assert!(out.contains("run-review-claimed"));
    assert!(out.contains("review_claimed"));
}

#[test]
fn ac11_cannot_accept_failure_and_decision_outcome_rules() {
    let ws = TestWorkspace::new("ac11");

    seed_run(&ws, "run-fail");
    seed_delivery(&ws, "run-fail", "msg-f", DeliveryOutcome::Failure);
    seed_claim(&ws, "run-fail", "msg-f", DeliveryOutcome::Failure);

    for invalid_decision in [ResolutionDecision::Accepted, ResolutionDecision::Rejected] {
        let err = record_resolution(
            ws.path(),
            RecordResolutionInput {
                run_id: rid("run-fail"),
                task_id: tid("TASK-001"),
                origin_thread_id: thread_id("origin-thread-1"),
                message_id: mid("msg-f"),
                delivery_outcome: DeliveryOutcome::Failure,
                payload_digest: dig("sha256:payload001"),
                decision: invalid_decision,
                reason: txt("attempting invalid decision"),
                evidence: txt("digest:sha256:payload001"),
                resolved_at: ts("2026-04-01T10:07:00Z"),
            },
        )
        .expect_err("failed delivery cannot be accepted or rejected");
        assert!(matches!(
            err,
            ProtocolError::InvalidDecisionForOutcome { .. }
        ));
    }

    seed_run(&ws, "run-ok");
    seed_delivery(&ws, "run-ok", "msg-s", DeliveryOutcome::Success);
    seed_claim(&ws, "run-ok", "msg-s", DeliveryOutcome::Success);

    let err = record_resolution(
        ws.path(),
        RecordResolutionInput {
            run_id: rid("run-ok"),
            task_id: tid("TASK-001"),
            origin_thread_id: thread_id("origin-thread-1"),
            message_id: mid("msg-s"),
            delivery_outcome: DeliveryOutcome::Success,
            payload_digest: dig("sha256:payload001"),
            decision: ResolutionDecision::FailureExplained,
            reason: txt("invalid for success"),
            evidence: txt("digest:sha256:payload001"),
            resolved_at: ts("2026-04-01T10:07:00Z"),
        },
    )
    .expect_err("success delivery cannot use failure_explained");
    assert!(matches!(
        err,
        ProtocolError::InvalidDecisionForOutcome { .. }
    ));

    assert!(matches!(
        NonEmptyText::new("   "),
        Err(ProtocolError::InvalidField { .. })
    ));
}

#[test]
fn ac12_no_early_ack_or_out_of_order_writes() {
    let ws = TestWorkspace::new("ac12");
    seed_run(&ws, "run-012");

    let claim_early = claim_delivery(
        ws.path(),
        ClaimDeliveryInput {
            run_id: rid("run-012"),
            task_id: tid("TASK-001"),
            origin_thread_id: thread_id("origin-thread-1"),
            message_id: mid("msg-012"),
            delivery_outcome: DeliveryOutcome::Success,
            payload_digest: dig("sha256:payload001"),
            claimed_at: ts("2026-04-01T10:06:00Z"),
        },
    )
    .expect_err("claim before delivery");
    assert!(matches!(claim_early, ProtocolError::InvalidOrder { .. }));

    let ack_input = RecordAckInput {
        run_id: rid("run-012"),
        task_id: tid("TASK-001"),
        origin_thread_id: thread_id("origin-thread-1"),
        message_id: mid("msg-012"),
        payload_digest: dig("sha256:payload001"),
        resolution_decision: ResolutionDecision::Accepted,
        resolved_at: ts("2026-04-01T10:07:00Z"),
        acknowledged_at: ts("2026-04-01T10:08:00Z"),
    };

    assert!(matches!(
        record_ack(ws.path(), ack_input.clone()),
        Err(ProtocolError::InvalidOrder { .. })
    ));

    seed_delivery(&ws, "run-012", "msg-012", DeliveryOutcome::Success);
    assert!(matches!(
        record_ack(ws.path(), ack_input.clone()),
        Err(ProtocolError::InvalidOrder { .. })
    ));

    let resolve_early = record_resolution(
        ws.path(),
        RecordResolutionInput {
            run_id: rid("run-012"),
            task_id: tid("TASK-001"),
            origin_thread_id: thread_id("origin-thread-1"),
            message_id: mid("msg-012"),
            delivery_outcome: DeliveryOutcome::Success,
            payload_digest: dig("sha256:payload001"),
            decision: ResolutionDecision::Accepted,
            reason: txt("early resolve"),
            evidence: txt("digest:sha256:payload001"),
            resolved_at: ts("2026-04-01T10:07:00Z"),
        },
    )
    .expect_err("resolution before claim");
    assert!(matches!(resolve_early, ProtocolError::InvalidOrder { .. }));

    seed_claim(&ws, "run-012", "msg-012", DeliveryOutcome::Success);
    assert!(matches!(
        record_ack(ws.path(), ack_input),
        Err(ProtocolError::InvalidOrder { .. })
    ));
}

#[test]
fn ac13_resolution_preserved_with_missing_ack() {
    let ws = TestWorkspace::new("ac13");

    seed_run(&ws, "run-ack-rej");
    seed_delivery(&ws, "run-ack-rej", "msg-1", DeliveryOutcome::Success);
    seed_claim(&ws, "run-ack-rej", "msg-1", DeliveryOutcome::Success);
    seed_resolution(
        &ws,
        "run-ack-rej",
        "msg-1",
        DeliveryOutcome::Success,
        ResolutionDecision::Rejected,
    );

    let status = query_status(ws.path(), &rid("run-ack-rej")).expect("ack_pending status");
    assert_eq!(status.state, RunState::AckPending);
    assert!(status.verify_ack_only);
    assert_eq!(
        status.resolution_decision,
        Some(ResolutionDecision::Rejected)
    );

    let cli_status = run_cli(ws.path(), &["status", "run-ack-rej"]);
    assert_eq!(cli_status.status.code(), Some(0));
    let status_out = String::from_utf8_lossy(&cli_status.stdout);
    assert!(status_out.contains("state: ack_pending"));
    assert!(status_out.contains("resolution: rejected"));
    assert!(status_out.contains("verify ACK only; do not re-review"));

    let cli_pending = run_cli(ws.path(), &["pending"]);
    assert_eq!(cli_pending.status.code(), Some(0));
    let pending_out = String::from_utf8_lossy(&cli_pending.stdout);
    assert!(pending_out.contains("run-ack-rej"));
    assert!(pending_out.contains("resolution: rejected"));
    assert!(pending_out.contains("verify ACK only; do not re-review"));
}

#[test]
fn ac14_acknowledged_disappears_from_pending_for_all_decisions() {
    let ws = TestWorkspace::new("ac14");

    // Accepted flow
    seed_run(&ws, "run-acc");
    seed_delivery(&ws, "run-acc", "msg-acc", DeliveryOutcome::Success);
    seed_claim(&ws, "run-acc", "msg-acc", DeliveryOutcome::Success);
    seed_resolution(
        &ws,
        "run-acc",
        "msg-acc",
        DeliveryOutcome::Success,
        ResolutionDecision::Accepted,
    );
    seed_ack(&ws, "run-acc", "msg-acc", ResolutionDecision::Accepted);

    // Rejected flow
    seed_run(&ws, "run-rej");
    seed_delivery(&ws, "run-rej", "msg-rej", DeliveryOutcome::Success);
    seed_claim(&ws, "run-rej", "msg-rej", DeliveryOutcome::Success);
    seed_resolution(
        &ws,
        "run-rej",
        "msg-rej",
        DeliveryOutcome::Success,
        ResolutionDecision::Rejected,
    );
    seed_ack(&ws, "run-rej", "msg-rej", ResolutionDecision::Rejected);

    // Failure explained flow
    seed_run(&ws, "run-exp");
    seed_delivery(&ws, "run-exp", "msg-exp", DeliveryOutcome::Failure);
    seed_claim(&ws, "run-exp", "msg-exp", DeliveryOutcome::Failure);
    seed_resolution(
        &ws,
        "run-exp",
        "msg-exp",
        DeliveryOutcome::Failure,
        ResolutionDecision::FailureExplained,
    );
    seed_ack(
        &ws,
        "run-exp",
        "msg-exp",
        ResolutionDecision::FailureExplained,
    );

    for (id, expected_decision) in [
        ("run-acc", ResolutionDecision::Accepted),
        ("run-rej", ResolutionDecision::Rejected),
        ("run-exp", ResolutionDecision::FailureExplained),
    ] {
        let st = query_status(ws.path(), &rid(id)).expect("completed status");
        assert_eq!(st.state, RunState::Completed);
        assert_eq!(st.resolution_decision, Some(expected_decision));
        assert!(st.acknowledged_at.is_some());
    }

    let pending = query_pending(ws.path()).expect("pending empty");
    assert!(pending.entries.is_empty());
    assert!(!pending.has_inconsistent);

    let cli_pending = run_cli(ws.path(), &["pending"]);
    assert_eq!(cli_pending.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&cli_pending.stdout),
        "No pending runs.\n"
    );
}

#[test]
fn ac15_corrupt_partial_out_of_order_and_schema_errors_visible_alongside_healthy() {
    let ws = TestWorkspace::new("ac15");

    // Healthy run alongside broken runs
    seed_run(&ws, "run-healthy");
    seed_delivery(&ws, "run-healthy", "msg-h", DeliveryOutcome::Success);

    let runs_root = ws.path().join(STORE_DIR_NAME).join("runs");

    // 1. Truncated / partial JSON
    seed_run(&ws, "run-truncated");
    fs::write(
        runs_root.join("run-truncated").join(DELIVERY_FILE),
        "{\"version\": 1, \"run_id\":",
    )
    .expect("write partial delivery");

    // 2. Unknown field rejected by strict schema
    seed_run(&ws, "run-unknown-field");
    fs::write(
        runs_root.join("run-unknown-field").join(DELIVERY_FILE),
        r#"{
  "version": 1,
  "run_id": "run-unknown-field",
  "task_id": "TASK-001",
  "origin_thread_id": "origin-thread-1",
  "input_digest": "sha256:input001",
  "message_id": "msg-u",
  "outcome": "success",
  "payload_digest": "sha256:payload001",
  "delivered_at": "2026-04-01T10:05:00Z",
  "extra_unknown": true
}"#,
    )
    .expect("write unknown field delivery");

    // 3. Unsupported protocol version
    let bad_ver_dir = runs_root.join("run-bad-version");
    fs::create_dir_all(&bad_ver_dir).expect("create bad version dir");
    fs::write(
        bad_ver_dir.join(RUN_FILE),
        r#"{
  "version": 99,
  "run_id": "run-bad-version",
  "task_id": "TASK-001",
  "origin_thread_id": "origin-thread-1",
  "input_digest": "sha256:input001",
  "created_at": "2026-04-01T10:00:00Z"
}"#,
    )
    .expect("write bad version run");

    // 4. Out-of-order: claim without delivery
    seed_run(&ws, "run-ooo-claim");
    fs::write(
        runs_root.join("run-ooo-claim").join(CLAIM_FILE),
        r#"{
  "version": 1,
  "run_id": "run-ooo-claim",
  "task_id": "TASK-001",
  "origin_thread_id": "origin-thread-1",
  "message_id": "msg-ooo",
  "delivery_outcome": "success",
  "payload_digest": "sha256:payload001",
  "claimed_at": "2026-04-01T10:06:00Z"
}"#,
    )
    .expect("write orphan claim");

    // 5. Out-of-order: ack without resolution
    seed_run(&ws, "run-ooo-ack");
    seed_delivery(&ws, "run-ooo-ack", "msg-oa", DeliveryOutcome::Success);
    seed_claim(&ws, "run-ooo-ack", "msg-oa", DeliveryOutcome::Success);
    fs::write(
        runs_root.join("run-ooo-ack").join(ACK_FILE),
        r#"{
  "version": 1,
  "run_id": "run-ooo-ack",
  "task_id": "TASK-001",
  "origin_thread_id": "origin-thread-1",
  "message_id": "msg-oa",
  "payload_digest": "sha256:payload001",
  "resolution_decision": "accepted",
  "resolved_at": "2026-04-01T10:07:00Z",
  "acknowledged_at": "2026-04-01T10:08:00Z"
}"#,
    )
    .expect("write orphan ack");

    // 6. Tampered cross-record binding
    seed_run(&ws, "run-tampered");
    fs::write(
        runs_root.join("run-tampered").join(DELIVERY_FILE),
        r#"{
  "version": 1,
  "run_id": "run-tampered",
  "task_id": "TASK-TAMPERED",
  "origin_thread_id": "origin-thread-1",
  "input_digest": "sha256:input001",
  "message_id": "msg-t",
  "outcome": "success",
  "payload_digest": "sha256:payload001",
  "delivered_at": "2026-04-01T10:05:00Z"
}"#,
    )
    .expect("write tampered delivery");

    let pending = query_pending(ws.path()).expect("pending includes healthy and corrupt");
    assert!(pending.has_inconsistent);
    assert_eq!(pending.entries.len(), 7);

    let by_key: BTreeMap<&str, &pairtern::RunStatus> = pending
        .entries
        .iter()
        .map(|e| (e.run_key.as_str(), e))
        .collect();
    assert_eq!(by_key["run-healthy"].state, RunState::AwaitingReview);
    for bad in [
        "run-truncated",
        "run-unknown-field",
        "run-bad-version",
        "run-ooo-claim",
        "run-ooo-ack",
        "run-tampered",
    ] {
        assert_eq!(
            by_key[bad].state,
            RunState::Inconsistent,
            "{bad} must be inconsistent"
        );
        assert!(!by_key[bad].issues.is_empty(), "{bad} must report issues");
    }

    let cli_pending = run_cli(ws.path(), &["pending"]);
    assert_eq!(cli_pending.status.code(), Some(1));
    let pending_out = String::from_utf8_lossy(&cli_pending.stdout);
    assert!(pending_out.contains("run-healthy"));
    assert!(pending_out.contains("awaiting_review"));
    assert!(pending_out.contains("run-truncated"));
    assert!(pending_out.contains("inconsistent"));

    let cli_status = run_cli(ws.path(), &["status", "run-truncated"]);
    assert_eq!(cli_status.status.code(), Some(1));
    let status_out = String::from_utf8_lossy(&cli_status.stdout);
    assert!(status_out.contains("state: inconsistent"));
}

#[test]
fn ac16_unsafe_paths_reserved_names_case_aliases_and_reparse_points() {
    let unsafe_ids = [
        "",
        ".",
        "..",
        "../escape",
        "a..b",
        "a/b",
        "a\\b",
        "C:\\temp\\run",
        "/tmp/run",
        "\\\\server\\share",
        "con",
        "prn",
        "aux",
        "nul",
        "com0",
        "com1",
        "com9",
        "lpt0",
        "lpt1",
        "lpt9",
        "con.txt",
        "nul.json",
        "com1.log",
        "run-1.",
        "run-1 ",
        "run-1:stream",
        "run-1:$data",
        "Run-Upper",
        "RUN-1",
    ];

    for raw in unsafe_ids {
        assert!(
            RunId::new(raw).is_err(),
            "unsafe run_id '{raw}' must be rejected"
        );
    }

    let ws = TestWorkspace::new("ac16");
    seed_run(&ws, "run-good");

    // CLI rejects unsafe IDs with exit code 2.
    for bad_arg in ["../escape", "con", "Run-Upper", "run-1:stream"] {
        let out = run_cli(ws.path(), &["status", bad_arg]);
        assert_eq!(out.status.code(), Some(2), "expected exit 2 for {bad_arg}");
    }

    // Manual on-disk uppercase directory triggers case-alias rejection on status and visibility on pending.
    let runs_root = ws.path().join(STORE_DIR_NAME).join("runs");
    fs::create_dir_all(runs_root.join("RUN-CASE-ALIAS")).expect("create uppercase dir");
    let alias_err = query_status(ws.path(), &rid("run-case-alias"))
        .expect_err("case alias on disk must be rejected");
    assert!(matches!(alias_err, ProtocolError::UnsafePath { .. }));

    let pending = query_pending(ws.path()).expect("pending lists case alias as inconsistent");
    assert!(pending.has_inconsistent);
    assert!(
        pending
            .entries
            .iter()
            .any(|e| e.run_key == "run-good" && e.state == RunState::Created)
    );
    assert!(
        pending
            .entries
            .iter()
            .any(|e| e.run_key == "RUN-CASE-ALIAS" && e.state == RunState::Inconsistent)
    );

    #[cfg(windows)]
    {
        let mut ws_junc = TestWorkspace::new("ac16_junc");
        seed_run(&ws_junc, "run-ok");

        // External target directory containing a valid-looking run.json.
        let ext_target = ws_junc.path().join("external-target");
        fs::create_dir_all(&ext_target).expect("create external target");
        fs::write(
            ext_target.join(RUN_FILE),
            r#"{
  "version": 1,
  "run_id": "run-junc",
  "task_id": "TASK-EXT",
  "origin_thread_id": "origin-thread-1",
  "input_digest": "sha256:ext",
  "created_at": "2026-04-01T10:00:00Z"
}"#,
        )
        .expect("write external run.json");

        let junction_run = ws_junc
            .path()
            .join(STORE_DIR_NAME)
            .join("runs")
            .join("run-junc");
        create_windows_junction(&junction_run, &ext_target);
        ws_junc.register_junction(junction_run.clone());

        let status_err = query_status(ws_junc.path(), &rid("run-junc"))
            .expect_err("junction run dir must be rejected");
        assert!(matches!(status_err, ProtocolError::UnsafePath { .. }));

        let pend = query_pending(ws_junc.path()).expect("pending must not follow junction");
        assert!(pend.has_inconsistent);
        let junc_entry = pend
            .entries
            .iter()
            .find(|e| e.run_key == "run-junc")
            .expect("junction surfaced");
        assert_eq!(junc_entry.state, RunState::Inconsistent);
        assert!(
            junc_entry.task_id.is_none(),
            "must never follow junction to read run.json"
        );
        assert!(
            pend.entries
                .iter()
                .any(|e| e.run_key == "run-ok" && e.state == RunState::Created)
        );

        // Ancestor node junction under store (.pairtern itself is a junction).
        let mut ws_anc = TestWorkspace::new("ac16_anc");
        let real_store = ws_anc.path().join("real-store");
        fs::create_dir_all(real_store.join("runs")).expect("create real store");
        let dot_pairtern_junc = ws_anc.path().join(STORE_DIR_NAME);
        create_windows_junction(&dot_pairtern_junc, &real_store);
        ws_anc.register_junction(dot_pairtern_junc);

        let anc_err = query_pending(ws_anc.path()).expect_err("ancestor junction rejected");
        assert!(matches!(anc_err, ProtocolError::UnsafePath { .. }));
        let cli_anc = run_cli(ws_anc.path(), &["pending"]);
        assert_eq!(cli_anc.status.code(), Some(1));
    }
}

#[cfg(windows)]
fn create_windows_junction(link: &Path, target: &Path) {
    let output = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .expect("run cmd mklink /J");
    assert!(
        output.status.success(),
        "mklink /J failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn ac17_status_unknown_run_nonzero_and_no_creation() {
    let ws = TestWorkspace::new("ac17");
    let out = run_cli(ws.path(), &["status", "unknown-run"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("not found"));
    assert!(!ws.path().join(STORE_DIR_NAME).exists());
}

#[test]
fn ac18_empty_pending_missing_root_succeeds_without_creating() {
    let ws = TestWorkspace::new("ac18");
    let out = run_cli(ws.path(), &["pending"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "No pending runs.\n");
    assert!(!ws.path().join(STORE_DIR_NAME).exists());
}

#[test]
fn ac19_repeated_cli_queries_preserve_exact_content() {
    let ws = TestWorkspace::new("ac19");
    seed_run(&ws, "run-a");
    seed_run(&ws, "run-b");
    seed_delivery(&ws, "run-b", "msg-b", DeliveryOutcome::Success);
    seed_claim(&ws, "run-b", "msg-b", DeliveryOutcome::Success);
    seed_resolution(
        &ws,
        "run-b",
        "msg-b",
        DeliveryOutcome::Success,
        ResolutionDecision::Accepted,
    );

    let before = snapshot_tree(ws.path());

    for _ in 0..3 {
        assert_eq!(run_cli(ws.path(), &["--help"]).status.code(), Some(0));
        assert_eq!(run_cli(ws.path(), &["pending"]).status.code(), Some(0));
        assert_eq!(
            run_cli(ws.path(), &["status", "run-a"]).status.code(),
            Some(0)
        );
        assert_eq!(
            run_cli(ws.path(), &["status", "run-b"]).status.code(),
            Some(0)
        );
        assert_eq!(
            run_cli(ws.path(), &["status", "missing"]).status.code(),
            Some(1)
        );
    }

    let after = snapshot_tree(ws.path());
    assert_eq!(before, after, "CLI queries must never modify disk contents");
}

#[test]
fn ac20_bilingual_documentation_consistent() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let en = fs::read_to_string(manifest_dir.join("docs").join("protocol.md"))
        .expect("read docs/protocol.md");
    let zh = fs::read_to_string(manifest_dir.join("docs").join("protocol.zh-CN.md"))
        .expect("read docs/protocol.zh-CN.md");

    assert!(!en.trim().is_empty());
    assert!(!zh.trim().is_empty());

    let en_sections = en.lines().filter(|l| l.starts_with("## ")).count();
    let zh_sections = zh.lines().filter(|l| l.starts_with("## ")).count();
    assert_eq!(en_sections, 6);
    assert_eq!(zh_sections, en_sections);

    let required_tokens = [
        "pairtern.exe",
        "ptern.cmd",
        "pairtern",
        "ptern",
        "PATH",
        RUN_FILE,
        DELIVERY_FILE,
        CLAIM_FILE,
        RESOLUTION_FILE,
        ACK_FILE,
        "created",
        "awaiting_review",
        "review_claimed",
        "awaiting_explanation",
        "explanation_claimed",
        "ack_pending",
        "completed",
        "inconsistent",
        "--help",
        "status <RUN_ID>",
        "pending",
        "handled",
    ];

    for token in required_tokens {
        assert!(en.contains(token), "docs/protocol.md missing '{token}'");
        assert!(
            zh.contains(token),
            "docs/protocol.zh-CN.md missing '{token}'"
        );
    }
}

#[test]
fn extra_wrong_bindings_rejected_at_every_step() {
    let ws = TestWorkspace::new("bindings");
    seed_run(&ws, "run-bind");

    // Wrong task_id on delivery
    let err = record_delivery(
        ws.path(),
        RecordDeliveryInput {
            run_id: rid("run-bind"),
            task_id: tid("TASK-WRONG"),
            origin_thread_id: thread_id("origin-thread-1"),
            input_digest: dig("sha256:input001"),
            message_id: mid("msg-b"),
            outcome: DeliveryOutcome::Success,
            payload_digest: dig("sha256:payload001"),
            delivered_at: ts("2026-04-01T10:05:00Z"),
        },
    )
    .expect_err("wrong task_id");
    assert!(matches!(
        err,
        ProtocolError::BindingMismatch {
            field: "task_id",
            ..
        }
    ));

    // Wrong input_digest on delivery
    let err = record_delivery(
        ws.path(),
        RecordDeliveryInput {
            run_id: rid("run-bind"),
            task_id: tid("TASK-001"),
            origin_thread_id: thread_id("origin-thread-1"),
            input_digest: dig("sha256:wrong"),
            message_id: mid("msg-b"),
            outcome: DeliveryOutcome::Success,
            payload_digest: dig("sha256:payload001"),
            delivered_at: ts("2026-04-01T10:05:00Z"),
        },
    )
    .expect_err("wrong input_digest");
    assert!(matches!(
        err,
        ProtocolError::BindingMismatch {
            field: "input_digest",
            ..
        }
    ));

    seed_delivery(&ws, "run-bind", "msg-b", DeliveryOutcome::Success);

    // Wrong payload_digest on claim
    let err = claim_delivery(
        ws.path(),
        ClaimDeliveryInput {
            run_id: rid("run-bind"),
            task_id: tid("TASK-001"),
            origin_thread_id: thread_id("origin-thread-1"),
            message_id: mid("msg-b"),
            delivery_outcome: DeliveryOutcome::Success,
            payload_digest: dig("sha256:wrong"),
            claimed_at: ts("2026-04-01T10:06:00Z"),
        },
    )
    .expect_err("wrong payload_digest on claim");
    assert!(matches!(
        err,
        ProtocolError::BindingMismatch {
            field: "payload_digest",
            ..
        }
    ));

    seed_claim(&ws, "run-bind", "msg-b", DeliveryOutcome::Success);

    // Wrong delivery_outcome on resolution
    let err = record_resolution(
        ws.path(),
        RecordResolutionInput {
            run_id: rid("run-bind"),
            task_id: tid("TASK-001"),
            origin_thread_id: thread_id("origin-thread-1"),
            message_id: mid("msg-b"),
            delivery_outcome: DeliveryOutcome::Failure,
            payload_digest: dig("sha256:payload001"),
            decision: ResolutionDecision::FailureExplained,
            reason: txt("wrong outcome"),
            evidence: txt("digest:sha256:payload001"),
            resolved_at: ts("2026-04-01T10:07:00Z"),
        },
    )
    .expect_err("wrong delivery_outcome on resolution");
    assert!(matches!(
        err,
        ProtocolError::BindingMismatch {
            field: "delivery_outcome",
            ..
        }
    ));

    seed_resolution(
        &ws,
        "run-bind",
        "msg-b",
        DeliveryOutcome::Success,
        ResolutionDecision::Accepted,
    );

    // Wrong resolution_decision on ACK
    let err = record_ack(
        ws.path(),
        RecordAckInput {
            run_id: rid("run-bind"),
            task_id: tid("TASK-001"),
            origin_thread_id: thread_id("origin-thread-1"),
            message_id: mid("msg-b"),
            payload_digest: dig("sha256:payload001"),
            resolution_decision: ResolutionDecision::Rejected,
            resolved_at: ts("2026-04-01T10:07:00Z"),
            acknowledged_at: ts("2026-04-01T10:08:00Z"),
        },
    )
    .expect_err("wrong resolution_decision on ack");
    assert!(matches!(
        err,
        ProtocolError::BindingMismatch {
            field: "resolution_decision",
            ..
        }
    ));

    // Wrong resolved_at on ACK
    let err = record_ack(
        ws.path(),
        RecordAckInput {
            run_id: rid("run-bind"),
            task_id: tid("TASK-001"),
            origin_thread_id: thread_id("origin-thread-1"),
            message_id: mid("msg-b"),
            payload_digest: dig("sha256:payload001"),
            resolution_decision: ResolutionDecision::Accepted,
            resolved_at: ts("2026-04-01T10:07:59Z"),
            acknowledged_at: ts("2026-04-01T10:08:00Z"),
        },
    )
    .expect_err("wrong resolved_at on ack");
    assert!(matches!(
        err,
        ProtocolError::BindingMismatch {
            field: "resolved_at",
            ..
        }
    ));
}

#[test]
fn extra_cli_help_readonly_rejection_and_deterministic_sort() {
    let ws = TestWorkspace::new("cli_extra");

    let help = run_cli(ws.path(), &["--help"]);
    assert_eq!(help.status.code(), Some(0));
    let help_out = String::from_utf8_lossy(&help.stdout);
    assert!(help_out.contains("pairtern"));
    assert!(help_out.contains("ptern"));
    assert!(help_out.contains("status <RUN_ID>"));
    assert!(help_out.contains("pending"));

    for invalid_args in [
        &[][..],
        &["claim", "run-1"][..],
        &["finish", "run-1"][..],
        &["status"][..],
        &["status", "run-1", "extra"][..],
        &["pending", "extra"][..],
    ] {
        let out = run_cli(ws.path(), invalid_args);
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {invalid_args:?}"
        );
    }
    assert!(!ws.path().join(STORE_DIR_NAME).exists());

    // Deterministic sorted order in pending
    seed_run(&ws, "run-charlie");
    seed_run(&ws, "run-alpha");
    seed_run(&ws, "run-bravo");

    let pending = run_cli(ws.path(), &["pending"]);
    assert_eq!(pending.status.code(), Some(0));
    let out = String::from_utf8_lossy(&pending.stdout);
    let pos_a = out.find("run-alpha").expect("alpha present");
    let pos_b = out.find("run-bravo").expect("bravo present");
    let pos_c = out.find("run-charlie").expect("charlie present");
    assert!(
        pos_a < pos_b && pos_b < pos_c,
        "pending must be deterministically sorted"
    );
}

#[test]
fn v3_top_level_object_validation_and_corrupt_record_handling() {
    let ws = TestWorkspace::new("v3_json_obj");
    let runs_root = ws.path().join(STORE_DIR_NAME).join("runs");

    // 1. Valid JSON object with legal RFC 8259 leading whitespace must succeed.
    let ws_ok_dir = runs_root.join("run-leading-ws");
    fs::create_dir_all(&ws_ok_dir).expect("create leading whitespace run dir");
    fs::write(
        ws_ok_dir.join(RUN_FILE),
        " \t\r\n{\n  \"version\": 1,\n  \"run_id\": \"run-leading-ws\",\n  \"task_id\": \"TASK-001\",\n  \"origin_thread_id\": \"origin-thread-1\",\n  \"input_digest\": \"sha256:input001\",\n  \"created_at\": \"2026-04-01T10:00:00Z\"\n}\n",
    )
    .expect("write leading whitespace run.json");
    let ok_status = query_status(ws.path(), &rid("run-leading-ws")).expect("status leading ws");
    assert_eq!(ok_status.state, RunState::Created);
    assert_eq!(
        run_cli(ws.path(), &["status", "run-leading-ws"])
            .status
            .code(),
        Some(0)
    );

    // 2. Positional array in run.json must be rejected as corrupt.
    let array_dir = runs_root.join("run-array");
    fs::create_dir_all(&array_dir).expect("create array run dir");
    let array_bytes = br#"[1,"one","task","thread","sha256:example","2026-04-01T10:00:00Z"]"#;
    fs::write(array_dir.join(RUN_FILE), array_bytes).expect("write positional array run.json");

    // 3. Duplicate key in run.json must be rejected (no intermediate Value collapse).
    let dup_dir = runs_root.join("run-dup-key");
    fs::create_dir_all(&dup_dir).expect("create dup-key run dir");
    let dup_bytes = br#"{
  "version": 1,
  "run_id": "run-dup-key",
  "task_id": "TASK-001",
  "task_id": "TASK-002",
  "origin_thread_id": "origin-thread-1",
  "input_digest": "sha256:input001",
  "created_at": "2026-04-01T10:00:00Z"
}"#;
    fs::write(dup_dir.join(RUN_FILE), dup_bytes).expect("write duplicate-key run.json");

    // 4. Unknown field in run.json must be rejected.
    let unknown_dir = runs_root.join("run-unknown-key");
    fs::create_dir_all(&unknown_dir).expect("create unknown-key run dir");
    let unknown_bytes = br#"{
  "version": 1,
  "run_id": "run-unknown-key",
  "task_id": "TASK-001",
  "origin_thread_id": "origin-thread-1",
  "input_digest": "sha256:input001",
  "created_at": "2026-04-01T10:00:00Z",
  "unexpected": 123
}"#;
    fs::write(unknown_dir.join(RUN_FILE), unknown_bytes).expect("write unknown-key run.json");

    // 5. Positional array in delivery.json must also be rejected.
    seed_run(&ws, "run-delivery-array");
    let delivery_array_bytes = br#"[1,"run-delivery-array","TASK-001","origin-thread-1","sha256:input001","msg-a","success","sha256:payload001","2026-04-01T10:05:00Z"]"#;
    fs::write(
        runs_root.join("run-delivery-array").join(DELIVERY_FILE),
        delivery_array_bytes,
    )
    .expect("write positional array delivery.json");

    // Check status, pending, CLI exit codes, write rejection, and immutability.
    let bad_run_cases: [(&str, &[u8]); 3] = [
        ("run-array", array_bytes),
        ("run-dup-key", dup_bytes),
        ("run-unknown-key", unknown_bytes),
    ];
    for (run_name, expected_bytes) in bad_run_cases {
        let st = query_status(ws.path(), &rid(run_name)).expect("status surfaces corrupt run");
        assert_eq!(st.state, RunState::Inconsistent, "{run_name} inconsistent");
        assert!(!st.issues.is_empty(), "{run_name} reports issues");

        let cli_st = run_cli(ws.path(), &["status", run_name]);
        assert_eq!(
            cli_st.status.code(),
            Some(1),
            "status exit 1 for {run_name}"
        );
        assert!(
            String::from_utf8_lossy(&cli_st.stdout).contains("state: inconsistent"),
            "status output marks {run_name} inconsistent"
        );

        let write_err = record_delivery(
            ws.path(),
            RecordDeliveryInput {
                run_id: rid(run_name),
                task_id: tid("TASK-001"),
                origin_thread_id: thread_id("origin-thread-1"),
                input_digest: dig("sha256:input001"),
                message_id: mid("msg-bad"),
                outcome: DeliveryOutcome::Success,
                payload_digest: dig("sha256:payload001"),
                delivered_at: ts("2026-04-01T10:05:00Z"),
            },
        )
        .expect_err("subsequent write must be rejected for corrupt run");
        assert!(
            matches!(write_err, ProtocolError::CorruptRecord { .. }),
            "expected CorruptRecord for {run_name}, got {write_err:?}"
        );

        let after_bytes =
            fs::read(runs_root.join(run_name).join(RUN_FILE)).expect("re-read corrupt run.json");
        assert_eq!(
            after_bytes.as_slice(),
            expected_bytes,
            "corrupt {run_name} run.json must remain unchanged"
        );
    }

    // Check delivery.json positional array case.
    let del_st = query_status(ws.path(), &rid("run-delivery-array")).expect("status delivery arr");
    assert_eq!(del_st.state, RunState::Inconsistent);
    let del_cli = run_cli(ws.path(), &["status", "run-delivery-array"]);
    assert_eq!(del_cli.status.code(), Some(1));
    let claim_err = claim_delivery(
        ws.path(),
        ClaimDeliveryInput {
            run_id: rid("run-delivery-array"),
            task_id: tid("TASK-001"),
            origin_thread_id: thread_id("origin-thread-1"),
            message_id: mid("msg-a"),
            delivery_outcome: DeliveryOutcome::Success,
            payload_digest: dig("sha256:payload001"),
            claimed_at: ts("2026-04-01T10:06:00Z"),
        },
    )
    .expect_err("claim must be rejected for corrupt array delivery");
    assert!(matches!(claim_err, ProtocolError::CorruptRecord { .. }));
    assert_eq!(
        fs::read(runs_root.join("run-delivery-array").join(DELIVERY_FILE))
            .expect("re-read delivery.json")
            .as_slice(),
        delivery_array_bytes
    );

    // Pending must surface all runs including the healthy one and all corrupt ones.
    let pending = query_pending(ws.path()).expect("query pending");
    assert!(pending.has_inconsistent);
    assert_eq!(pending.entries.len(), 5);
    let pending_cli = run_cli(ws.path(), &["pending"]);
    assert_eq!(pending_cli.status.code(), Some(1));
    let pending_out = String::from_utf8_lossy(&pending_cli.stdout);
    for name in [
        "run-leading-ws",
        "run-array",
        "run-dup-key",
        "run-unknown-key",
        "run-delivery-array",
    ] {
        assert!(pending_out.contains(name), "pending missing {name}");
    }
}

#[test]
fn v3_test_workspace_exclusive_creation_preserves_existing_dir_and_sentinel() {
    let root = TestWorkspace::new("v3_ws_root");
    let existing_dir = root.path().join("preexisting-workspace");
    fs::create_dir(&existing_dir).expect("create preexisting directory");
    let sentinel_path = existing_dir.join("sentinel.txt");
    let sentinel_bytes = b"DO_NOT_DELETE_NON_OWNED_WORKSPACE\n";
    fs::write(&sentinel_path, sentinel_bytes).expect("write sentinel file");

    let err = match TestWorkspace::create_exclusive_at(existing_dir.clone()) {
        Ok(_) => panic!("create_exclusive_at must reject pre-existing directory"),
        Err(err) => err,
    };
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);

    assert!(existing_dir.is_dir(), "existing directory must remain");
    assert_eq!(
        fs::read(&sentinel_path).expect("sentinel file must remain"),
        sentinel_bytes,
        "sentinel file bytes must be preserved untouched"
    );
}
