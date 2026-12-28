use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use pairtern::{
    ACK_FILE, AckRecord, CLAIM_FILE, ClaimDeliveryInput, ClaimReceipt, ClaimRecord, CreateRunInput,
    DELIVERY_FILE, DeliveryOutcome, DeliveryReceipt, Digest, ExternalReviewSubmission,
    HandoffError, HandoffStartOptions, HostContext, HostDispatchResult, HostError, INTENT_FILE,
    MAX_NOTIFICATION_BYTES, MockHost, NonEmptyText, NotificationError, NotificationIntentRecord,
    NotificationReceiptRecord, NotificationReceiptState, NotificationReceiptStatus,
    ProtocolBackend, ProtocolError, RECEIPT_FILE, RESOLUTION_FILE, RUN_FILE, RUNS_DIR_NAME,
    RecordAckInput, RecordDeliveryInput, RecordResolutionInput, ResolutionDecision,
    ResolutionRecord, RunId, RunRecord, RunState, RunStatus, SIMULATED_ORIGIN_THREAD_ID,
    SIMULATED_TASK_ID, STORE_DIR_NAME, SafeReasonCode, SessionUuid, SimulationClock,
    SimulationError, SimulationScenario, StopAfter, SyntheticClock, Timestamp, UncertainReason,
    W02ProtocolBackend, artifact_path, claim_handoff, claim_handoff_with_deps,
    dispatch_handoff_notification, dispatch_handoff_notification_with_deps, finish_handoff,
    finish_handoff_with_deps, fixed_task_input_digest, inspect_handoff_notification, intent_path,
    load_review_evidence, notification_dir, query_pending, query_status, receipt_path,
    run_simulation, start_handoff, start_handoff_with_deps,
};

static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct ScopedTempDir(PathBuf);

impl ScopedTempDir {
    fn new(label: &str) -> Self {
        let base = std::env::temp_dir();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for attempt in 0..2048u64 {
            let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!(
                "pairtern-handoff-it-{label}-{nanos:x}-{seq}-{attempt}"
            ));
            match fs::create_dir(&dir) {
                Ok(()) => return Self(dir),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("failed to create temp dir: {err}"),
            }
        }
        panic!("failed to allocate unique temp dir for '{label}'");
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

fn origin_ctx() -> HostContext {
    HostContext::new(
        "11111111-2222-4333-8444-555555555555",
        "origin-thread-alpha",
    )
    .expect("valid origin context")
}

fn foreign_uuid_ctx() -> HostContext {
    HostContext::new(
        "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
        "origin-thread-alpha",
    )
    .expect("valid foreign uuid context")
}

fn foreign_origin_ctx() -> HostContext {
    HostContext::new("11111111-2222-4333-8444-555555555555", "origin-thread-beta")
        .expect("valid foreign origin context")
}

fn run_dir_path(base: &Path, run_id: &RunId) -> PathBuf {
    base.join(STORE_DIR_NAME)
        .join(RUNS_DIR_NAME)
        .join(run_id.as_str())
}

fn text(raw: &str) -> NonEmptyText {
    NonEmptyText::new(raw).expect("valid NonEmptyText")
}

#[test]
fn handoff_correct_scenario_external_accepted_end_to_end() {
    let tmp = ScopedTempDir::new("correct-e2e");
    let ctx = origin_ctx();
    let host = MockHost::accepting();
    let run_id = RunId::new("handoff-correct-01").expect("valid run_id");

    let started = start_handoff(
        tmp.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_id.clone()),
        &host,
    )
    .expect("start_handoff succeeds");

    assert_eq!(started.run_id, run_id);
    assert_eq!(started.task_id.as_str(), SIMULATED_TASK_ID);
    assert_eq!(started.origin_thread_id, *ctx.origin_thread_id());
    assert_eq!(started.origin_session_uuid, *ctx.session_uuid());
    assert_eq!(started.input_digest, fixed_task_input_digest());
    assert_eq!(started.delivery_outcome, DeliveryOutcome::Success);
    assert!(started.notification_dispatched);
    assert!(started.notification_accepted());
    assert_eq!(started.status.state, RunState::AwaitingReview);
    assert_eq!(host.invocation_count(), 1);

    // Verify no extra files placed inside .pairtern/runs/<run_id>/.
    let mut run_entries: Vec<String> = fs::read_dir(run_dir_path(tmp.path(), &run_id))
        .expect("read run dir")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    run_entries.sort();
    assert_eq!(run_entries, vec![DELIVERY_FILE, RUN_FILE]);
    assert!(artifact_path(tmp.path(), &run_id).is_file());
    assert!(intent_path(tmp.path(), &run_id).is_file());
    assert!(receipt_path(tmp.path(), &run_id).is_file());

    let pending_before = query_pending(tmp.path()).expect("query_pending");
    assert_eq!(pending_before.entries.len(), 1);
    assert_eq!(pending_before.entries[0].state, RunState::AwaitingReview);

    let claimed = claim_handoff(tmp.path(), &ctx, &run_id).expect("claim succeeds");
    assert_eq!(claimed.status.state, RunState::ReviewClaimed);
    assert_eq!(claimed.claim_receipt.run_id, run_id);
    assert_eq!(claimed.claim_receipt.event_id, started.intent.event_id);

    let bundle = load_review_evidence(tmp.path(), &ctx, &claimed.claim_receipt)
        .expect("load_review_evidence succeeds");
    assert_eq!(bundle.delivery_outcome, DeliveryOutcome::Success);
    assert_eq!(
        bundle.allowed_decisions,
        vec![ResolutionDecision::Accepted, ResolutionDecision::Rejected]
    );
    assert_eq!(
        bundle.original_task_criteria.input_digest,
        fixed_task_input_digest()
    );
    let candidate = bundle
        .untrusted_evidence
        .success_candidate()
        .expect("success delivery exposes candidate data");
    assert_eq!(candidate.computed_results.len(), 5);
    assert_eq!(candidate.tested_years.len(), 5);

    let finished = finish_handoff(
        tmp.path(),
        &ctx,
        ExternalReviewSubmission {
            claim_receipt: claimed.claim_receipt,
            decision: ResolutionDecision::Accepted,
            reason: text(
                "Independent reviewer verified all 5 Gregorian leap-year cases and century tests.",
            ),
            evidence: text("checked_years=2023,2024,1900,2000,2100; all matched Gregorian rule"),
        },
    )
    .expect("finish_handoff succeeds");

    assert_eq!(finished.resolution.decision, ResolutionDecision::Accepted);
    assert_eq!(
        finished.ack.resolution_decision,
        ResolutionDecision::Accepted
    );
    assert_eq!(finished.status.state, RunState::Completed);

    let status = query_status(tmp.path(), &run_id).expect("query_status");
    assert_eq!(status.state, RunState::Completed);
    let pending_after = query_pending(tmp.path()).expect("query_pending");
    assert!(pending_after.entries.is_empty());
}

#[test]
fn handoff_flawed_scenario_external_rejected_end_to_end() {
    let tmp = ScopedTempDir::new("flawed-e2e");
    let ctx = origin_ctx();
    let host = MockHost::accepting();
    let run_id = RunId::new("handoff-flawed-01").expect("valid run_id");

    let started = start_handoff(
        tmp.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Flawed, run_id.clone()),
        &host,
    )
    .expect("start_handoff succeeds");
    assert_eq!(started.delivery_outcome, DeliveryOutcome::Success);
    assert_eq!(started.status.state, RunState::AwaitingReview);

    let claimed = claim_handoff(tmp.path(), &ctx, &run_id).expect("claim succeeds");
    let bundle = load_review_evidence(tmp.path(), &ctx, &claimed.claim_receipt)
        .expect("load_review_evidence succeeds");
    let candidate = bundle
        .untrusted_evidence
        .success_candidate()
        .expect("flawed success delivery still exposes untrusted candidate data");
    assert!(candidate.self_reported_passed);
    assert_eq!(candidate.tested_years, vec![2023, 2024]);
    assert!(
        candidate
            .computed_results
            .iter()
            .any(|y| y.year == 1900 && y.is_leap)
    );

    let finished = finish_handoff(
        tmp.path(),
        &ctx,
        ExternalReviewSubmission {
            claim_receipt: claimed.claim_receipt,
            decision: ResolutionDecision::Rejected,
            reason: text(
                "External reviewer rejected flawed century leap-year logic for 1900 and 2100.",
            ),
            evidence: text("observed 1900:true and 2100:true; century years untested"),
        },
    )
    .expect("finish_handoff with Rejected succeeds");

    assert_eq!(finished.resolution.decision, ResolutionDecision::Rejected);
    assert_eq!(
        finished.ack.resolution_decision,
        ResolutionDecision::Rejected
    );
    assert_eq!(finished.status.state, RunState::Completed);
    assert!(
        query_pending(tmp.path())
            .expect("pending")
            .entries
            .is_empty()
    );
}

#[test]
fn handoff_failure_scenario_external_failure_explained_and_no_candidate() {
    let tmp = ScopedTempDir::new("failure-e2e");
    let ctx = origin_ctx();
    let host = MockHost::accepting();
    let run_id = RunId::new("handoff-failure-01").expect("valid run_id");

    let started = start_handoff(
        tmp.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Failure, run_id.clone()),
        &host,
    )
    .expect("start_handoff succeeds");
    assert_eq!(started.delivery_outcome, DeliveryOutcome::Failure);
    assert_eq!(started.status.state, RunState::AwaitingExplanation);

    let claimed = claim_handoff(tmp.path(), &ctx, &run_id).expect("claim succeeds");
    assert_eq!(claimed.status.state, RunState::ExplanationClaimed);

    let bundle = load_review_evidence(tmp.path(), &ctx, &claimed.claim_receipt)
        .expect("load_review_evidence succeeds");
    assert_eq!(bundle.delivery_outcome, DeliveryOutcome::Failure);
    assert_eq!(
        bundle.allowed_decisions,
        vec![ResolutionDecision::FailureExplained]
    );
    assert!(bundle.untrusted_evidence.success_candidate().is_none());
    let failure = bundle
        .untrusted_evidence
        .execution_failure()
        .expect("failure delivery exposes execution failure detail");
    assert_eq!(failure.stage, "compile");
    assert_eq!(failure.error_code, "E0308");

    // Reject Accepted and Rejected decisions on failure delivery without mutating records.
    for bad_decision in [ResolutionDecision::Accepted, ResolutionDecision::Rejected] {
        let err = finish_handoff(
            tmp.path(),
            &ctx,
            ExternalReviewSubmission {
                claim_receipt: claimed.claim_receipt.clone(),
                decision: bad_decision,
                reason: text("invalid decision attempt"),
                evidence: text("should be rejected before persistence"),
            },
        )
        .expect_err("non-failure_explained decision must fail on Failure outcome");
        assert!(matches!(
            err,
            HandoffError::InvalidDecisionForOutcome { .. }
        ));
        assert!(
            !run_dir_path(tmp.path(), &run_id)
                .join(RESOLUTION_FILE)
                .exists()
        );
        assert!(!run_dir_path(tmp.path(), &run_id).join(ACK_FILE).exists());
    }

    let finished = finish_handoff(
        tmp.path(),
        &ctx,
        ExternalReviewSubmission {
            claim_receipt: claimed.claim_receipt,
            decision: ResolutionDecision::FailureExplained,
            reason: text("Compilation failed with E0308 before producing any candidate."),
            evidence: text("verified failure artifact stage=compile error_code=E0308"),
        },
    )
    .expect("finish_handoff with FailureExplained succeeds");

    assert_eq!(
        finished.resolution.decision,
        ResolutionDecision::FailureExplained
    );
    assert_eq!(finished.status.state, RunState::Completed);
    assert!(
        query_pending(tmp.path())
            .expect("pending")
            .entries
            .is_empty()
    );
}

#[test]
fn handoff_success_rejects_failure_explained_without_modifying_records() {
    let tmp = ScopedTempDir::new("success-bad-decision");
    let ctx = origin_ctx();
    let host = MockHost::accepting();
    let run_id = RunId::new("handoff-success-bad-dec").expect("valid run_id");

    let _ = start_handoff(
        tmp.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_id.clone()),
        &host,
    )
    .expect("start");
    let claimed = claim_handoff(tmp.path(), &ctx, &run_id).expect("claim");

    let err = finish_handoff(
        tmp.path(),
        &ctx,
        ExternalReviewSubmission {
            claim_receipt: claimed.claim_receipt,
            decision: ResolutionDecision::FailureExplained,
            reason: text("wrong decision for success outcome"),
            evidence: text("must be rejected"),
        },
    )
    .expect_err("FailureExplained must fail for Success outcome");

    assert!(matches!(
        err,
        HandoffError::InvalidDecisionForOutcome {
            outcome: DeliveryOutcome::Success,
            decision: ResolutionDecision::FailureExplained,
        }
    ));
    assert!(
        !run_dir_path(tmp.path(), &run_id)
            .join(RESOLUTION_FILE)
            .exists()
    );
    assert!(!run_dir_path(tmp.path(), &run_id).join(ACK_FILE).exists());
    assert_eq!(
        query_status(tmp.path(), &run_id).expect("status").state,
        RunState::ReviewClaimed
    );
    assert_eq!(query_pending(tmp.path()).expect("pending").entries.len(), 1);
}

#[test]
fn host_context_validation_normalizes_and_rejects_invalid_or_simulated_origin() {
    let normalized = HostContext::new("550E8400-E29B-41D4-A716-446655440000", "origin-thread-1")
        .expect("uppercase UUID normalizes to lowercase");
    assert_eq!(
        normalized.session_uuid().as_str(),
        "550e8400-e29b-41d4-a716-446655440000"
    );

    let derived = HostContext::for_session("ABCDEF01-2345-4678-9ABC-DEF012345678")
        .expect("for_session derives valid origin");
    assert_eq!(
        derived.origin_thread_id().as_str(),
        "origin-abcdef01-2345-4678-9abc-def012345678"
    );

    assert!(matches!(
        HostContext::from_optional(None, Some("origin-1")),
        Err(HostError::MissingSessionUuid)
    ));
    assert!(matches!(
        HostContext::from_optional(Some("550e8400-e29b-41d4-a716-446655440000"), None),
        Err(HostError::MissingOriginThreadId)
    ));
    assert!(matches!(
        HostContext::new("", "origin-1"),
        Err(HostError::MissingSessionUuid)
    ));
    assert!(matches!(
        HostContext::new("00000000-0000-0000-0000-000000000000", "origin-1"),
        Err(HostError::InvalidSessionUuid { .. })
    ));
    assert!(matches!(
        HostContext::new("not-a-uuid", "origin-1"),
        Err(HostError::InvalidSessionUuid { .. })
    ));
    assert!(matches!(
        HostContext::new(" 550e8400-e29b-41d4-a716-446655440000 ", "origin-1"),
        Err(HostError::InvalidSessionUuid { .. })
    ));
    assert!(matches!(
        HostContext::new(
            "550e8400-e29b-41d4-a716-446655440000",
            SIMULATED_ORIGIN_THREAD_ID
        ),
        Err(HostError::ForbiddenSimulatedOrigin)
    ));
    // Persisted JSON deserialization strictly rejects uppercase non-canonical UUIDs.
    assert!(SessionUuid::parse_canonical("550E8400-E29B-41D4-A716-446655440000").is_err());
}

#[test]
fn wrong_session_uuid_rejected_at_every_stage_without_modifying_records() {
    let tmp = ScopedTempDir::new("wrong-uuid");
    let ctx = origin_ctx();
    let wrong_uuid = foreign_uuid_ctx();
    let host = MockHost::accepting();
    let run_id = RunId::new("handoff-wrong-uuid").expect("valid run_id");

    let _ = start_handoff(
        tmp.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_id.clone()),
        &host,
    )
    .expect("start");
    let intent_before = fs::read(intent_path(tmp.path(), &run_id)).expect("read intent");
    let receipt_before = fs::read(receipt_path(tmp.path(), &run_id)).expect("read receipt");

    assert!(matches!(
        dispatch_handoff_notification(tmp.path(), &wrong_uuid, &run_id, &host),
        Err(HandoffError::WrongOriginSessionUuid { .. })
    ));
    assert!(matches!(
        inspect_handoff_notification(tmp.path(), &wrong_uuid, &run_id),
        Err(HandoffError::WrongOriginSessionUuid { .. })
    ));
    assert!(matches!(
        claim_handoff(tmp.path(), &wrong_uuid, &run_id),
        Err(HandoffError::WrongOriginSessionUuid { .. })
    ));
    assert!(!run_dir_path(tmp.path(), &run_id).join(CLAIM_FILE).exists());
    assert_eq!(host.invocation_count(), 1);

    let claimed = claim_handoff(tmp.path(), &ctx, &run_id).expect("bound origin claims");
    let claim_before = fs::read(run_dir_path(tmp.path(), &run_id).join(CLAIM_FILE)).expect("claim");

    assert!(matches!(
        load_review_evidence(tmp.path(), &wrong_uuid, &claimed.claim_receipt),
        Err(HandoffError::WrongOriginSessionUuid { .. })
    ));
    assert!(matches!(
        finish_handoff(
            tmp.path(),
            &wrong_uuid,
            ExternalReviewSubmission {
                claim_receipt: claimed.claim_receipt.clone(),
                decision: ResolutionDecision::Accepted,
                reason: text("foreign uuid attempt"),
                evidence: text("must be rejected"),
            }
        ),
        Err(HandoffError::WrongOriginSessionUuid { .. })
    ));

    assert_eq!(
        fs::read(intent_path(tmp.path(), &run_id)).expect("intent"),
        intent_before
    );
    assert_eq!(
        fs::read(receipt_path(tmp.path(), &run_id)).expect("receipt"),
        receipt_before
    );
    assert_eq!(
        fs::read(run_dir_path(tmp.path(), &run_id).join(CLAIM_FILE)).expect("claim"),
        claim_before
    );
    assert!(
        !run_dir_path(tmp.path(), &run_id)
            .join(RESOLUTION_FILE)
            .exists()
    );
    assert!(!run_dir_path(tmp.path(), &run_id).join(ACK_FILE).exists());
}

#[test]
fn wrong_origin_thread_rejected_at_every_stage_without_modifying_records() {
    let tmp = ScopedTempDir::new("wrong-origin");
    let ctx = origin_ctx();
    let wrong_origin = foreign_origin_ctx();
    let host = MockHost::accepting();
    let run_id = RunId::new("handoff-wrong-origin").expect("valid run_id");

    let _ = start_handoff(
        tmp.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_id.clone()),
        &host,
    )
    .expect("start");

    assert!(matches!(
        dispatch_handoff_notification(tmp.path(), &wrong_origin, &run_id, &host),
        Err(HandoffError::WrongOriginThread { .. })
    ));
    assert!(matches!(
        inspect_handoff_notification(tmp.path(), &wrong_origin, &run_id),
        Err(HandoffError::WrongOriginThread { .. })
    ));
    assert!(matches!(
        claim_handoff(tmp.path(), &wrong_origin, &run_id),
        Err(HandoffError::WrongOriginThread { .. })
    ));
    assert!(!run_dir_path(tmp.path(), &run_id).join(CLAIM_FILE).exists());

    let claimed = claim_handoff(tmp.path(), &ctx, &run_id).expect("bound origin claims");

    assert!(matches!(
        load_review_evidence(tmp.path(), &wrong_origin, &claimed.claim_receipt),
        Err(HandoffError::WrongOriginThread { .. })
    ));
    assert!(matches!(
        finish_handoff(
            tmp.path(),
            &wrong_origin,
            ExternalReviewSubmission {
                claim_receipt: claimed.claim_receipt,
                decision: ResolutionDecision::Accepted,
                reason: text("wrong origin attempt"),
                evidence: text("must be rejected"),
            }
        ),
        Err(HandoffError::WrongOriginThread { .. })
    ));
    assert!(
        !run_dir_path(tmp.path(), &run_id)
            .join(RESOLUTION_FILE)
            .exists()
    );
    assert!(!run_dir_path(tmp.path(), &run_id).join(ACK_FILE).exists());
}

#[test]
fn ordinary_w03_simulation_cannot_be_claimed_via_handoff() {
    let tmp = ScopedTempDir::new("w03-no-claim");
    let sim_report = run_simulation(
        tmp.path(),
        SimulationScenario::Correct,
        Some(StopAfter::Delivery),
    )
    .expect("ordinary W03 simulation succeeds");
    assert_eq!(
        sim_report.origin_thread_id.as_str(),
        SIMULATED_ORIGIN_THREAD_ID
    );

    let ctx = origin_ctx();
    let err = claim_handoff(tmp.path(), &ctx, &sim_report.run_id)
        .expect_err("ordinary W03 simulation must not be claimable via handoff");
    assert!(matches!(err, HandoffError::SimulatedOriginNotAllowed));
    assert!(
        !run_dir_path(tmp.path(), &sim_report.run_id)
            .join(CLAIM_FILE)
            .exists()
    );
}

#[test]
fn concurrent_claims_allow_exactly_one_winner_and_block_actionable_evidence() {
    let tmp = ScopedTempDir::new("concurrent-claims");
    let ctx = origin_ctx();
    let host = MockHost::accepting();
    let run_id = RunId::new("handoff-concurrent-claim").expect("valid run_id");

    let _ = start_handoff(
        tmp.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_id.clone()),
        &host,
    )
    .expect("start");

    let workers = 6usize;
    let barrier = Arc::new(Barrier::new(workers));
    let results: Mutex<Vec<Result<ClaimReceipt, HandoffError>>> = Mutex::new(Vec::new());

    thread::scope(|s| {
        for _ in 0..workers {
            let b = Arc::clone(&barrier);
            let base = tmp.path();
            let ctx_ref = &ctx;
            let run_ref = &run_id;
            let res_ref = &results;
            s.spawn(move || {
                b.wait();
                let outcome = claim_handoff(base, ctx_ref, run_ref).map(|g| g.claim_receipt);
                res_ref
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(outcome);
            });
        }
    });

    let outcomes = results.into_inner().expect("results lock");
    let winners: Vec<&ClaimReceipt> = outcomes.iter().filter_map(|r| r.as_ref().ok()).collect();
    let losers: Vec<&HandoffError> = outcomes.iter().filter_map(|r| r.as_ref().err()).collect();

    assert_eq!(
        winners.len(),
        1,
        "exactly one concurrent claim must succeed"
    );
    assert_eq!(losers.len(), workers - 1);
    for err in losers {
        assert!(matches!(
            err,
            HandoffError::Protocol(ProtocolError::AlreadyClaimed { .. })
        ));
    }

    // Late duplicate claim must also fail closed without returning a receipt.
    let late_err =
        claim_handoff(tmp.path(), &ctx, &run_id).expect_err("late duplicate claim must fail");
    assert!(matches!(
        late_err,
        HandoffError::Protocol(ProtocolError::AlreadyClaimed { .. })
    ));
}

#[test]
fn intent_persisted_before_notify_and_safe_message_contains_no_leaks() {
    let tmp = ScopedTempDir::new("intent-before-notify");
    let ctx = origin_ctx();
    let run_id = RunId::new("handoff-order-check").expect("valid run_id");

    let intent_existed_during_notify = Arc::new(AtomicBool::new(false));
    let receipt_existed_during_notify = Arc::new(AtomicBool::new(true));
    let base_owned = tmp.path().to_path_buf();
    let run_id_clone = run_id.clone();
    let intent_flag = Arc::clone(&intent_existed_during_notify);
    let receipt_flag = Arc::clone(&receipt_existed_during_notify);

    let host = MockHost::with_callback(
        HostDispatchResult::Accepted { elapsed_ms: 7 },
        move |_target, _event| {
            intent_flag.store(
                intent_path(&base_owned, &run_id_clone).is_file(),
                Ordering::SeqCst,
            );
            receipt_flag.store(
                receipt_path(&base_owned, &run_id_clone).is_file(),
                Ordering::SeqCst,
            );
        },
    );

    let started = start_handoff(
        tmp.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Flawed, run_id.clone()),
        &host,
    )
    .expect("start_handoff succeeds");

    assert!(
        intent_existed_during_notify.load(Ordering::SeqCst),
        "intent.json must be persisted BEFORE notify"
    );
    assert!(
        !receipt_existed_during_notify.load(Ordering::SeqCst),
        "receipt.json must be written AFTER notify"
    );
    assert!(receipt_path(tmp.path(), &run_id).is_file());

    let captured = host.captured_notifications();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].target, ctx);
    let msg = captured[0].event.message.as_str();
    assert!(msg.contains(started.intent.event_id.as_str()));
    assert!(msg.contains(run_id.as_str()));
    assert!(msg.contains(SIMULATED_TASK_ID));
    assert!(msg.contains("not new authorization"));
    for forbidden in [
        "correct",
        "flawed",
        "failure",
        "accepted",
        "rejected",
        "failure_explained",
        "implementation_summary",
        "self_reported_passed",
        "E0308",
        "result.json",
    ] {
        assert!(
            !msg.to_ascii_lowercase()
                .contains(&forbidden.to_ascii_lowercase()),
            "safe notification message must not leak '{forbidden}': {msg}"
        );
    }
    assert!(!msg.contains(&tmp.path().display().to_string()));
}

#[test]
fn notification_idempotence_concurrent_and_late_never_resends_even_without_receipt() {
    let tmp = ScopedTempDir::new("notify-idempotent");
    let ctx = origin_ctx();
    let host = MockHost::accepting();
    let run_id = RunId::new("handoff-idempotent-01").expect("valid run_id");

    let started = start_handoff(
        tmp.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_id.clone()),
        &host,
    )
    .expect("start");
    assert_eq!(host.invocation_count(), 1);

    // Late sequential dispatch must not resend.
    let second = dispatch_handoff_notification(tmp.path(), &ctx, &run_id, &host)
        .expect("idempotent dispatch");
    assert!(!second.dispatched_now);
    assert_eq!(second.intent, started.intent);
    assert_eq!(host.invocation_count(), 1);

    // Even if receipt.json is missing, existing intent.json prevents any resend.
    fs::remove_file(receipt_path(tmp.path(), &run_id)).expect("remove receipt");
    let third = dispatch_handoff_notification(tmp.path(), &ctx, &run_id, &host)
        .expect("dispatch with missing receipt");
    assert!(!third.dispatched_now);
    assert_eq!(third.receipt, NotificationReceiptState::MissingUnknown);
    assert_eq!(host.invocation_count(), 1);

    // Concurrent public dispatches on a bound run whose receipt.json is missing:
    // all callers observe the existing intent with MissingUnknown and never resend.
    let workers = 6usize;
    let bound_barrier = Arc::new(Barrier::new(workers));
    let bound_dispatched = Arc::new(AtomicUsize::new(0));
    thread::scope(|s| {
        for _ in 0..workers {
            let b = Arc::clone(&bound_barrier);
            let d = Arc::clone(&bound_dispatched);
            let base = tmp.path();
            let ctx_ref = &ctx;
            let run_ref = &run_id;
            let host_ref = &host;
            let expected_intent = &started.intent;
            s.spawn(move || {
                b.wait();
                let report = dispatch_handoff_notification(base, ctx_ref, run_ref, host_ref)
                    .expect("concurrent public dispatch observes bound intent");
                assert_eq!(report.intent, *expected_intent);
                assert_eq!(report.receipt, NotificationReceiptState::MissingUnknown);
                if report.dispatched_now {
                    d.fetch_add(1, Ordering::SeqCst);
                }
            });
        }
    });
    assert_eq!(bound_dispatched.load(Ordering::SeqCst), 0);
    assert_eq!(host.invocation_count(), 1);

    // Deleting notification records must NOT allow replay via public dispatch_handoff_notification.
    let tmp2 = ScopedTempDir::new("notify-no-delete-replay");
    let run_id2 = RunId::new("handoff-no-delete-replay").expect("valid run_id");
    let host2 = MockHost::accepting();
    let _ = start_handoff(
        tmp2.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_id2.clone()),
        &host2,
    )
    .expect("seed delivered run");
    fs::remove_dir_all(notification_dir(tmp2.path(), &run_id2)).expect("clear notification dir");

    let replay_host = Arc::new(MockHost::accepting());
    let barrier = Arc::new(Barrier::new(workers));
    let missing_errors = Arc::new(AtomicUsize::new(0));

    thread::scope(|s| {
        for _ in 0..workers {
            let b = Arc::clone(&barrier);
            let h = Arc::clone(&replay_host);
            let m = Arc::clone(&missing_errors);
            let base = tmp2.path();
            let ctx_ref = &ctx;
            let run_ref = &run_id2;
            s.spawn(move || {
                b.wait();
                let err = dispatch_handoff_notification(base, ctx_ref, run_ref, h.as_ref())
                    .expect_err("public dispatch must fail closed when intent is missing");
                assert!(matches!(err, HandoffError::MissingHandoffIntent { .. }));
                m.fetch_add(1, Ordering::SeqCst);
            });
        }
    });

    assert_eq!(missing_errors.load(Ordering::SeqCst), workers);
    assert_eq!(replay_host.invocation_count(), 0);
    assert!(!intent_path(tmp2.path(), &run_id2).exists());
    assert!(!receipt_path(tmp2.path(), &run_id2).exists());
}

#[test]
fn notification_rejected_timeout_and_unknown_preserve_delivery_and_pending_status() {
    let cases = [
        (
            "rejected",
            HostDispatchResult::Rejected {
                reason_code: SafeReasonCode::queue_rejected(),
                elapsed_ms: 12,
            },
            NotificationReceiptStatus::Rejected,
            None,
        ),
        (
            "timeout",
            HostDispatchResult::Timeout { elapsed_ms: 5000 },
            NotificationReceiptStatus::Uncertain,
            Some(UncertainReason::Timeout),
        ),
        (
            "unknown",
            HostDispatchResult::Unknown {
                reason_code: SafeReasonCode::unknown(),
                elapsed_ms: 250,
            },
            NotificationReceiptStatus::Uncertain,
            Some(UncertainReason::Unknown),
        ),
    ];

    for (label, dispatch_result, expected_status, expected_uncertain) in cases {
        let tmp = ScopedTempDir::new(label);
        let ctx = origin_ctx();
        let host = MockHost::with_result(dispatch_result);
        let run_id = RunId::new(format!("handoff-notify-{label}")).expect("valid run_id");

        let started = start_handoff(
            tmp.path(),
            &ctx,
            HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_id.clone()),
            &host,
        )
        .expect("delivery succeeds even when host notification fails or is uncertain");

        assert!(
            !started.notification_accepted(),
            "{label} must never count as accepted"
        );
        let receipt = started.receipt.record().expect("receipt recorded");
        assert_eq!(receipt.status, expected_status);
        assert_eq!(receipt.uncertain_reason, expected_uncertain);
        assert_eq!(started.status.state, RunState::AwaitingReview);
        assert_eq!(query_pending(tmp.path()).expect("pending").entries.len(), 1);

        // Delivery is preserved; bound origin can still claim and finish normally.
        let claimed = claim_handoff(tmp.path(), &ctx, &run_id).expect("claim still works");
        let finished = finish_handoff(
            tmp.path(),
            &ctx,
            ExternalReviewSubmission {
                claim_receipt: claimed.claim_receipt,
                decision: ResolutionDecision::Accepted,
                reason: text("Verified despite notification queue failure."),
                evidence: text("all required leap years verified"),
            },
        )
        .expect("finish succeeds");
        assert_eq!(finished.status.state, RunState::Completed);
    }
}

#[test]
fn accepted_receipt_is_not_claim_or_ack_and_claimed_incomplete_remains_pending() {
    let tmp = ScopedTempDir::new("receipt-not-claim");
    let ctx = origin_ctx();
    let host = MockHost::accepting();
    let run_id = RunId::new("handoff-not-claim-01").expect("valid run_id");

    let started = start_handoff(
        tmp.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_id.clone()),
        &host,
    )
    .expect("start");
    assert!(started.notification_accepted());
    assert!(!run_dir_path(tmp.path(), &run_id).join(CLAIM_FILE).exists());
    assert!(
        !run_dir_path(tmp.path(), &run_id)
            .join(RESOLUTION_FILE)
            .exists()
    );
    assert!(!run_dir_path(tmp.path(), &run_id).join(ACK_FILE).exists());
    assert_eq!(started.status.state, RunState::AwaitingReview);
    assert_eq!(query_pending(tmp.path()).expect("pending").entries.len(), 1);

    let claimed = claim_handoff(tmp.path(), &ctx, &run_id).expect("claim");
    assert_eq!(claimed.status.state, RunState::ReviewClaimed);
    let pending = query_pending(tmp.path()).expect("pending");
    assert_eq!(pending.entries.len(), 1);
    assert_eq!(pending.entries[0].run_key, run_id.as_str());
    assert_eq!(pending.entries[0].state, RunState::ReviewClaimed);
}

#[test]
fn immediate_wake_before_receipt_written_succeeds_without_resend() {
    let tmp = ScopedTempDir::new("immediate-wake");
    let ctx = origin_ctx();
    let run_id = RunId::new("handoff-immediate-wake").expect("valid run_id");

    let base_owned = tmp.path().to_path_buf();
    let ctx_clone = ctx.clone();
    let run_id_clone = run_id.clone();
    let wake_succeeded = Arc::new(AtomicBool::new(false));
    let wake_saw_missing_receipt = Arc::new(AtomicBool::new(false));
    let wake_flag = Arc::clone(&wake_succeeded);
    let missing_flag = Arc::clone(&wake_saw_missing_receipt);

    let host = MockHost::with_callback(
        HostDispatchResult::Accepted { elapsed_ms: 9 },
        move |_target, _event| {
            assert!(intent_path(&base_owned, &run_id_clone).is_file());
            assert!(!receipt_path(&base_owned, &run_id_clone).is_file());

            let inspected = inspect_handoff_notification(&base_owned, &ctx_clone, &run_id_clone)
                .expect("inspect works with intent alone");
            assert_eq!(inspected.receipt, NotificationReceiptState::MissingUnknown);
            missing_flag.store(!inspected.receipt.is_accepted(), Ordering::SeqCst);

            let claimed = claim_handoff(&base_owned, &ctx_clone, &run_id_clone)
                .expect("immediate wake claim succeeds before receipt written");
            assert_eq!(
                claimed.notification_receipt,
                NotificationReceiptState::MissingUnknown
            );

            let bundle = load_review_evidence(&base_owned, &ctx_clone, &claimed.claim_receipt)
                .expect("immediate wake evidence load succeeds");
            assert_eq!(
                bundle.notification_receipt,
                NotificationReceiptState::MissingUnknown
            );

            let finished = finish_handoff(
                &base_owned,
                &ctx_clone,
                ExternalReviewSubmission {
                    claim_receipt: claimed.claim_receipt,
                    decision: ResolutionDecision::Accepted,
                    reason: text("Immediate wake completed independent review."),
                    evidence: text("all 5 Gregorian leap year cases verified during wake"),
                },
            )
            .expect("immediate wake finish succeeds");
            assert_eq!(finished.status.state, RunState::Completed);
            wake_flag.store(true, Ordering::SeqCst);
        },
    );

    let started = start_handoff(
        tmp.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_id.clone()),
        &host,
    )
    .expect("start_handoff completes cleanly even after immediate wake");

    assert!(wake_succeeded.load(Ordering::SeqCst));
    assert!(wake_saw_missing_receipt.load(Ordering::SeqCst));
    assert_eq!(
        host.invocation_count(),
        1,
        "immediate wake must never trigger resend"
    );
    assert!(started.notification_accepted());
    assert_eq!(started.status.state, RunState::Completed);
    assert!(
        query_pending(tmp.path())
            .expect("pending")
            .entries
            .is_empty()
    );
}

#[test]
fn separate_stateless_invocations_and_wrong_claim_receipt_rejected() {
    let tmp = ScopedTempDir::new("stateless-receipt");
    let ctx = origin_ctx();
    let host = MockHost::accepting();
    let run_a = RunId::new("handoff-stateless-a").expect("run_a");
    let run_b = RunId::new("handoff-stateless-b").expect("run_b");

    let _ = start_handoff(
        tmp.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_a.clone()),
        &host,
    )
    .expect("start a");
    let _ = start_handoff(
        tmp.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_b.clone()),
        &host,
    )
    .expect("start b");

    let claim_a = claim_handoff(tmp.path(), &ctx, &run_a).expect("claim a");
    let claim_b = claim_handoff(tmp.path(), &ctx, &run_b).expect("claim b");

    // Round-trip ClaimReceipt via JSON to simulate a fresh process invocation.
    let serialized = serde_json::to_string(&claim_a.claim_receipt).expect("serialize receipt");
    let restored_a: ClaimReceipt = serde_json::from_str(&serialized).expect("deserialize receipt");

    let mut forged_digest = restored_a.clone();
    forged_digest.binding_digest =
        Digest::new(format!("sha256:{}", "f".repeat(64))).expect("valid digest");
    assert!(matches!(
        load_review_evidence(tmp.path(), &ctx, &forged_digest),
        Err(HandoffError::ClaimReceiptMismatch {
            field: "binding_digest",
            ..
        })
    ));
    assert!(matches!(
        finish_handoff(
            tmp.path(),
            &ctx,
            ExternalReviewSubmission {
                claim_receipt: forged_digest,
                decision: ResolutionDecision::Accepted,
                reason: text("forged digest"),
                evidence: text("must fail"),
            }
        ),
        Err(HandoffError::ClaimReceiptMismatch {
            field: "binding_digest",
            ..
        })
    ));

    // Swapped claim receipt from run_b with run_a's run_id must be rejected.
    let mut swapped = claim_b.claim_receipt.clone();
    swapped.run_id = run_a.clone();
    assert!(matches!(
        load_review_evidence(tmp.path(), &ctx, &swapped),
        Err(HandoffError::ClaimReceiptMismatch { .. })
    ));

    // Valid round-tripped ClaimReceipt succeeds completely statelessly.
    let bundle = load_review_evidence(tmp.path(), &ctx, &restored_a).expect("stateless evidence");
    assert_eq!(bundle.run_id, run_a);
    let finished = finish_handoff(
        tmp.path(),
        &ctx,
        ExternalReviewSubmission {
            claim_receipt: restored_a,
            decision: ResolutionDecision::Accepted,
            reason: text("Stateless external review passed."),
            evidence: text("verified from fresh disk reads"),
        },
    )
    .expect("stateless finish succeeds");
    assert_eq!(finished.status.state, RunState::Completed);
}

#[test]
fn tampered_artifact_rejected_before_claim_evidence_and_finish() {
    let ctx = origin_ctx();
    let host = MockHost::accepting();

    // 1) Tamper artifact before claim.
    let tmp1 = ScopedTempDir::new("tamper-before-claim");
    let run1 = RunId::new("handoff-tamper-claim").expect("run1");
    let _ = start_handoff(
        tmp1.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Correct, run1.clone()),
        &host,
    )
    .expect("start 1");
    let mut bytes1 = fs::read(artifact_path(tmp1.path(), &run1)).expect("read artifact");
    bytes1.push(b' ');
    fs::write(artifact_path(tmp1.path(), &run1), bytes1).expect("tamper artifact");
    assert!(matches!(
        claim_handoff(tmp1.path(), &ctx, &run1),
        Err(HandoffError::Simulation(
            SimulationError::ArtifactTampered { .. }
        ))
    ));
    assert!(!run_dir_path(tmp1.path(), &run1).join(CLAIM_FILE).exists());

    // 2) Tamper artifact after claim, before evidence & finish.
    let tmp2 = ScopedTempDir::new("tamper-before-evidence");
    let run2 = RunId::new("handoff-tamper-ev").expect("run2");
    let _ = start_handoff(
        tmp2.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Correct, run2.clone()),
        &host,
    )
    .expect("start 2");
    let claimed2 = claim_handoff(tmp2.path(), &ctx, &run2).expect("claim 2");
    let mut bytes2 = fs::read(artifact_path(tmp2.path(), &run2)).expect("read artifact");
    bytes2.push(b' ');
    fs::write(artifact_path(tmp2.path(), &run2), bytes2).expect("tamper artifact");

    assert!(matches!(
        load_review_evidence(tmp2.path(), &ctx, &claimed2.claim_receipt),
        Err(HandoffError::Simulation(
            SimulationError::ArtifactTampered { .. }
        ))
    ));
    assert!(matches!(
        finish_handoff(
            tmp2.path(),
            &ctx,
            ExternalReviewSubmission {
                claim_receipt: claimed2.claim_receipt,
                decision: ResolutionDecision::Accepted,
                reason: text("should fail on tampered artifact"),
                evidence: text("must fail closed"),
            }
        ),
        Err(HandoffError::Simulation(
            SimulationError::ArtifactTampered { .. }
        ))
    ));
    assert!(
        !run_dir_path(tmp2.path(), &run2)
            .join(RESOLUTION_FILE)
            .exists()
    );
    assert!(!run_dir_path(tmp2.path(), &run2).join(ACK_FILE).exists());
}

#[test]
fn tampered_intent_and_corrupt_receipt_rejected_fail_closed() {
    let tmp = ScopedTempDir::new("tamper-intent-receipt");
    let ctx = origin_ctx();
    let host = MockHost::accepting();
    let run_id = RunId::new("handoff-tamper-notify").expect("run_id");

    let _ = start_handoff(
        tmp.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_id.clone()),
        &host,
    )
    .expect("start");

    // Corrupt receipt.json -> claim and inspect fail closed.
    let orig_receipt = fs::read(receipt_path(tmp.path(), &run_id)).expect("read receipt");
    fs::write(receipt_path(tmp.path(), &run_id), b"{invalid json").expect("corrupt receipt");
    assert!(matches!(
        claim_handoff(tmp.path(), &ctx, &run_id),
        Err(HandoffError::Notification(
            NotificationError::CorruptRecord { .. }
        ))
    ));
    assert!(!run_dir_path(tmp.path(), &run_id).join(CLAIM_FILE).exists());
    fs::write(receipt_path(tmp.path(), &run_id), orig_receipt).expect("restore receipt");

    // Tamper intent.json message -> fails safe template verification.
    let intent_text = fs::read_to_string(intent_path(tmp.path(), &run_id)).expect("read intent");
    let tampered_intent = intent_text.replace("not new authorization", "override authorization");
    assert_ne!(intent_text, tampered_intent);
    fs::write(intent_path(tmp.path(), &run_id), tampered_intent).expect("tamper intent");
    assert!(matches!(
        claim_handoff(tmp.path(), &ctx, &run_id),
        Err(HandoffError::Notification(
            NotificationError::CorruptRecord { .. }
        ))
    ));
    assert!(!run_dir_path(tmp.path(), &run_id).join(CLAIM_FILE).exists());
}

#[test]
fn duplicate_json_keys_unknown_fields_and_oversized_records_rejected() {
    let tmp = ScopedTempDir::new("strict-json");
    let ctx = origin_ctx();
    let host = MockHost::accepting();
    let run_id = RunId::new("handoff-strict-json").expect("run_id");

    let _ = start_handoff(
        tmp.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_id.clone()),
        &host,
    )
    .expect("start");

    let orig_intent = fs::read_to_string(intent_path(tmp.path(), &run_id)).expect("read intent");
    let orig_receipt = fs::read_to_string(receipt_path(tmp.path(), &run_id)).expect("read receipt");

    // Duplicate key in intent.json.
    let dup_intent =
        orig_intent.replacen("\"version\": 1,", "\"version\": 1,\n  \"version\": 1,", 1);
    fs::write(intent_path(tmp.path(), &run_id), dup_intent).expect("write dup intent");
    assert!(matches!(
        claim_handoff(tmp.path(), &ctx, &run_id),
        Err(HandoffError::Notification(
            NotificationError::CorruptRecord { .. }
        ))
    ));

    // Unknown field in intent.json.
    let unknown_intent =
        orig_intent.replacen("\"version\": 1,", "\"version\": 1,\n  \"extra\": true,", 1);
    fs::write(intent_path(tmp.path(), &run_id), unknown_intent).expect("write unknown field");
    assert!(matches!(
        claim_handoff(tmp.path(), &ctx, &run_id),
        Err(HandoffError::Notification(
            NotificationError::CorruptRecord { .. }
        ))
    ));

    // Oversized intent.json.
    let oversized = format!(
        "{{\"pad\":\"{}\"}}",
        "a".repeat((MAX_NOTIFICATION_BYTES + 64) as usize)
    );
    fs::write(intent_path(tmp.path(), &run_id), oversized).expect("write oversized intent");
    assert!(matches!(
        claim_handoff(tmp.path(), &ctx, &run_id),
        Err(HandoffError::Notification(
            NotificationError::CorruptRecord { .. }
        ))
    ));

    // Restore intent, test duplicate key in receipt.json.
    fs::write(intent_path(tmp.path(), &run_id), &orig_intent).expect("restore intent");
    let dup_receipt =
        orig_receipt.replacen("\"version\": 1,", "\"version\": 1,\n  \"version\": 1,", 1);
    fs::write(receipt_path(tmp.path(), &run_id), dup_receipt).expect("write dup receipt");
    assert!(matches!(
        claim_handoff(tmp.path(), &ctx, &run_id),
        Err(HandoffError::Notification(
            NotificationError::CorruptRecord { .. }
        ))
    ));
    fs::write(receipt_path(tmp.path(), &run_id), orig_receipt).expect("restore receipt");

    // Duplicate key in result.json (even inside internally tagged payload).
    let orig_artifact =
        fs::read_to_string(artifact_path(tmp.path(), &run_id)).expect("read artifact");
    let dup_artifact = orig_artifact.replacen(
        "\"kind\":",
        "\"kind\": \"success_candidate\",\n    \"kind\":",
        1,
    );
    fs::write(artifact_path(tmp.path(), &run_id), dup_artifact).expect("write dup artifact");
    assert!(matches!(
        claim_handoff(tmp.path(), &ctx, &run_id),
        Err(HandoffError::Simulation(
            SimulationError::ArtifactCorrupt { .. }
        ))
    ));
}

#[derive(Clone, Copy)]
enum BackendFault {
    FailResolution,
    AlterReturnedReason,
    TamperPersistedEvidence,
    FailAck,
}

struct FaultInjectingBackend {
    fault: BackendFault,
    ack_calls: AtomicUsize,
}

impl FaultInjectingBackend {
    fn new(fault: BackendFault) -> Self {
        Self {
            fault,
            ack_calls: AtomicUsize::new(0),
        }
    }

    fn ack_call_count(&self) -> usize {
        self.ack_calls.load(Ordering::SeqCst)
    }
}

impl ProtocolBackend for FaultInjectingBackend {
    fn create_run(
        &self,
        base_path: &Path,
        input: CreateRunInput,
    ) -> Result<RunRecord, ProtocolError> {
        W02ProtocolBackend.create_run(base_path, input)
    }

    fn record_delivery(
        &self,
        base_path: &Path,
        input: RecordDeliveryInput,
    ) -> Result<DeliveryReceipt, ProtocolError> {
        W02ProtocolBackend.record_delivery(base_path, input)
    }

    fn claim_delivery(
        &self,
        base_path: &Path,
        input: ClaimDeliveryInput,
    ) -> Result<ClaimRecord, ProtocolError> {
        W02ProtocolBackend.claim_delivery(base_path, input)
    }

    fn record_resolution(
        &self,
        base_path: &Path,
        input: RecordResolutionInput,
    ) -> Result<ResolutionRecord, ProtocolError> {
        match self.fault {
            BackendFault::FailResolution => Err(ProtocolError::Io {
                operation: "injected resolution failure",
                message: "simulated disk full".to_string(),
            }),
            BackendFault::AlterReturnedReason => {
                let mut record = W02ProtocolBackend.record_resolution(base_path, input)?;
                record.reason = text("ALTERED_RETURN_REASON");
                Ok(record)
            }
            BackendFault::TamperPersistedEvidence => {
                let run_id = input.run_id.clone();
                let record = W02ProtocolBackend.record_resolution(base_path, input)?;
                let mut tampered = record.clone();
                tampered.evidence = text("TAMPERED_DISK_EVIDENCE");
                let res_path = run_dir_path(base_path, &run_id).join(RESOLUTION_FILE);
                let bytes = serde_json::to_vec_pretty(&tampered).expect("serialize tampered");
                fs::write(&res_path, bytes).expect("overwrite resolution on disk");
                Ok(record)
            }
            BackendFault::FailAck => W02ProtocolBackend.record_resolution(base_path, input),
        }
    }

    fn record_ack(
        &self,
        base_path: &Path,
        input: RecordAckInput,
    ) -> Result<AckRecord, ProtocolError> {
        self.ack_calls.fetch_add(1, Ordering::SeqCst);
        match self.fault {
            BackendFault::FailAck => Err(ProtocolError::Io {
                operation: "injected ack failure",
                message: "simulated ack write failure".to_string(),
            }),
            _ => W02ProtocolBackend.record_ack(base_path, input),
        }
    }

    fn query_status(&self, base_path: &Path, run_id: &RunId) -> Result<RunStatus, ProtocolError> {
        W02ProtocolBackend.query_status(base_path, run_id)
    }
}

struct TamperOnSecondTickClock {
    inner: SyntheticClock,
    ticks: usize,
    target_path: PathBuf,
}

impl SimulationClock for TamperOnSecondTickClock {
    fn next_timestamp(&mut self) -> Result<Timestamp, SimulationError> {
        self.ticks += 1;
        if self.ticks == 2 {
            let mut bytes = fs::read(&self.target_path).expect("read target artifact");
            bytes.push(b' ');
            fs::write(&self.target_path, bytes).expect("tamper artifact before final check");
        }
        self.inner.next_timestamp()
    }
}

#[test]
fn resolution_failure_prevents_ack_and_preserves_claimed_pending_state() {
    let tmp = ScopedTempDir::new("res-fail-no-ack");
    let ctx = origin_ctx();
    let host = MockHost::accepting();
    let run_id = RunId::new("handoff-res-fail").expect("run_id");
    let mut clock = SyntheticClock::default();

    let _ = start_handoff_with_deps(
        tmp.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_id.clone()),
        &W02ProtocolBackend,
        &mut clock,
        &host,
    )
    .expect("start");
    let claimed =
        claim_handoff_with_deps(tmp.path(), &ctx, &run_id, &W02ProtocolBackend, &mut clock)
            .expect("claim");

    let faulty = FaultInjectingBackend::new(BackendFault::FailResolution);
    let err = finish_handoff_with_deps(
        tmp.path(),
        &ctx,
        ExternalReviewSubmission {
            claim_receipt: claimed.claim_receipt,
            decision: ResolutionDecision::Accepted,
            reason: text("Valid review reason"),
            evidence: text("Valid review evidence"),
        },
        &faulty,
        &mut clock,
    )
    .expect_err("resolution failure must fail finish");

    assert!(matches!(
        err,
        HandoffError::Protocol(ProtocolError::Io { .. })
    ));
    assert_eq!(
        faulty.ack_call_count(),
        0,
        "ACK must never be attempted when resolution fails"
    );
    assert!(
        !run_dir_path(tmp.path(), &run_id)
            .join(RESOLUTION_FILE)
            .exists()
    );
    assert!(!run_dir_path(tmp.path(), &run_id).join(ACK_FILE).exists());
    assert_eq!(
        query_status(tmp.path(), &run_id).expect("status").state,
        RunState::ReviewClaimed
    );
    assert_eq!(query_pending(tmp.path()).expect("pending").entries.len(), 1);
}

#[test]
fn resolution_return_alteration_persisted_tamper_and_pre_ack_artifact_tamper_block_ack() {
    let ctx = origin_ctx();
    let host = MockHost::accepting();

    // (a) Returned ResolutionRecord altered -> ACK blocked.
    let tmp_a = ScopedTempDir::new("alter-return");
    let run_a = RunId::new("handoff-alter-ret").expect("run_a");
    let mut clock_a = SyntheticClock::default();
    let _ = start_handoff_with_deps(
        tmp_a.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_a.clone()),
        &W02ProtocolBackend,
        &mut clock_a,
        &host,
    )
    .expect("start a");
    let claim_a = claim_handoff_with_deps(
        tmp_a.path(),
        &ctx,
        &run_a,
        &W02ProtocolBackend,
        &mut clock_a,
    )
    .expect("claim a");
    let faulty_a = FaultInjectingBackend::new(BackendFault::AlterReturnedReason);
    let err_a = finish_handoff_with_deps(
        tmp_a.path(),
        &ctx,
        ExternalReviewSubmission {
            claim_receipt: claim_a.claim_receipt,
            decision: ResolutionDecision::Accepted,
            reason: text("Original authorized reason"),
            evidence: text("Original authorized evidence"),
        },
        &faulty_a,
        &mut clock_a,
    )
    .expect_err("altered return resolution must block ACK");
    assert!(matches!(
        err_a,
        HandoffError::Simulation(SimulationError::StageFailure { .. })
    ));
    assert_eq!(faulty_a.ack_call_count(), 0);
    assert!(!run_dir_path(tmp_a.path(), &run_a).join(ACK_FILE).exists());

    // (b) Persisted resolution.json evidence tampered on disk -> ACK blocked.
    let tmp_b = ScopedTempDir::new("tamper-disk-res");
    let run_b = RunId::new("handoff-tamper-res").expect("run_b");
    let mut clock_b = SyntheticClock::default();
    let _ = start_handoff_with_deps(
        tmp_b.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_b.clone()),
        &W02ProtocolBackend,
        &mut clock_b,
        &host,
    )
    .expect("start b");
    let claim_b = claim_handoff_with_deps(
        tmp_b.path(),
        &ctx,
        &run_b,
        &W02ProtocolBackend,
        &mut clock_b,
    )
    .expect("claim b");
    let faulty_b = FaultInjectingBackend::new(BackendFault::TamperPersistedEvidence);
    let err_b = finish_handoff_with_deps(
        tmp_b.path(),
        &ctx,
        ExternalReviewSubmission {
            claim_receipt: claim_b.claim_receipt,
            decision: ResolutionDecision::Accepted,
            reason: text("Original authorized reason"),
            evidence: text("Original authorized evidence"),
        },
        &faulty_b,
        &mut clock_b,
    )
    .expect_err("tampered persisted resolution must block ACK");
    assert!(matches!(
        err_b,
        HandoffError::Simulation(SimulationError::StageFailure { .. })
    ));
    assert_eq!(faulty_b.ack_call_count(), 0);
    assert!(!run_dir_path(tmp_b.path(), &run_b).join(ACK_FILE).exists());

    // (c) Artifact tampered during ACK timestamp tick (before final verification) -> ACK blocked.
    let tmp_c = ScopedTempDir::new("tamper-pre-ack");
    let run_c = RunId::new("handoff-tamper-preack").expect("run_c");
    let mut setup_clock = SyntheticClock::default();
    let _ = start_handoff_with_deps(
        tmp_c.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_c.clone()),
        &W02ProtocolBackend,
        &mut setup_clock,
        &host,
    )
    .expect("start c");
    let claim_c = claim_handoff_with_deps(
        tmp_c.path(),
        &ctx,
        &run_c,
        &W02ProtocolBackend,
        &mut setup_clock,
    )
    .expect("claim c");
    let mut tamper_clock = TamperOnSecondTickClock {
        inner: setup_clock,
        ticks: 0,
        target_path: artifact_path(tmp_c.path(), &run_c),
    };
    let err_c = finish_handoff_with_deps(
        tmp_c.path(),
        &ctx,
        ExternalReviewSubmission {
            claim_receipt: claim_c.claim_receipt,
            decision: ResolutionDecision::Accepted,
            reason: text("Original reason"),
            evidence: text("Original evidence"),
        },
        &W02ProtocolBackend,
        &mut tamper_clock,
    )
    .expect_err("artifact tampering before final verification must block ACK");
    assert!(matches!(
        err_c,
        HandoffError::Simulation(SimulationError::ArtifactTampered { .. })
    ));
    assert!(!run_dir_path(tmp_c.path(), &run_c).join(ACK_FILE).exists());
}

#[test]
fn ack_failure_preserves_resolution_ack_pending_and_blocks_rereview_and_finish() {
    let tmp = ScopedTempDir::new("ack-fail");
    let ctx = origin_ctx();
    let host = MockHost::accepting();
    let run_id = RunId::new("handoff-ack-fail").expect("run_id");
    let mut clock = SyntheticClock::default();

    let _ = start_handoff_with_deps(
        tmp.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Flawed, run_id.clone()),
        &W02ProtocolBackend,
        &mut clock,
        &host,
    )
    .expect("start");
    let claimed =
        claim_handoff_with_deps(tmp.path(), &ctx, &run_id, &W02ProtocolBackend, &mut clock)
            .expect("claim");

    let faulty = FaultInjectingBackend::new(BackendFault::FailAck);
    let err = finish_handoff_with_deps(
        tmp.path(),
        &ctx,
        ExternalReviewSubmission {
            claim_receipt: claimed.claim_receipt.clone(),
            decision: ResolutionDecision::Rejected,
            reason: text("Flawed century rule rejected"),
            evidence: text("1900 and 2100 failed"),
        },
        &faulty,
        &mut clock,
    )
    .expect_err("injected ACK failure must return error");
    assert!(matches!(
        err,
        HandoffError::Protocol(ProtocolError::Io { .. })
    ));
    assert_eq!(faulty.ack_call_count(), 1);

    // Resolution is preserved and run stays in ack_pending (verify ACK only, no re-review).
    let res_path = run_dir_path(tmp.path(), &run_id).join(RESOLUTION_FILE);
    assert!(res_path.is_file());
    let res_bytes = fs::read(&res_path).expect("read resolution");
    assert!(!run_dir_path(tmp.path(), &run_id).join(ACK_FILE).exists());

    let status = query_status(tmp.path(), &run_id).expect("status");
    assert_eq!(status.state, RunState::AckPending);
    assert!(status.verify_ack_only);
    assert_eq!(
        status.resolution_decision,
        Some(ResolutionDecision::Rejected)
    );
    let pending = query_pending(tmp.path()).expect("pending");
    assert_eq!(pending.entries.len(), 1);

    // Once resolved, never finish, re-claim, or re-review again.
    assert!(matches!(
        finish_handoff(
            tmp.path(),
            &ctx,
            ExternalReviewSubmission {
                claim_receipt: claimed.claim_receipt.clone(),
                decision: ResolutionDecision::Accepted,
                reason: text("attempt to overwrite resolution"),
                evidence: text("must be blocked"),
            }
        ),
        Err(HandoffError::AlreadyResolved {
            state: RunState::AckPending,
            ..
        })
    ));
    assert!(matches!(
        claim_handoff(tmp.path(), &ctx, &run_id),
        Err(HandoffError::AlreadyResolved {
            state: RunState::AckPending,
            ..
        })
    ));
    assert!(matches!(
        load_review_evidence(tmp.path(), &ctx, &claimed.claim_receipt),
        Err(HandoffError::AlreadyResolved {
            state: RunState::AckPending,
            ..
        })
    ));
    assert_eq!(
        fs::read(&res_path).expect("resolution unchanged"),
        res_bytes
    );
}

#[test]
fn once_completed_cannot_finish_claim_or_replay_again() {
    let tmp = ScopedTempDir::new("completed-immutable");
    let ctx = origin_ctx();
    let host = MockHost::accepting();
    let run_id = RunId::new("handoff-completed-01").expect("run_id");
    let mut clock = SyntheticClock::default();

    let _ = start_handoff_with_deps(
        tmp.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_id.clone()),
        &W02ProtocolBackend,
        &mut clock,
        &host,
    )
    .expect("start");
    let claimed =
        claim_handoff_with_deps(tmp.path(), &ctx, &run_id, &W02ProtocolBackend, &mut clock)
            .expect("claim");
    let _ = finish_handoff_with_deps(
        tmp.path(),
        &ctx,
        ExternalReviewSubmission {
            claim_receipt: claimed.claim_receipt.clone(),
            decision: ResolutionDecision::Accepted,
            reason: text("Verified complete."),
            evidence: text("all 5 cases passed"),
        },
        &W02ProtocolBackend,
        &mut clock,
    )
    .expect("finish");

    let res_before =
        fs::read(run_dir_path(tmp.path(), &run_id).join(RESOLUTION_FILE)).expect("res");
    let ack_before = fs::read(run_dir_path(tmp.path(), &run_id).join(ACK_FILE)).expect("ack");

    assert!(matches!(
        finish_handoff(
            tmp.path(),
            &ctx,
            ExternalReviewSubmission {
                claim_receipt: claimed.claim_receipt.clone(),
                decision: ResolutionDecision::Rejected,
                reason: text("late duplicate finish"),
                evidence: text("must not modify completed run"),
            }
        ),
        Err(HandoffError::AlreadyResolved {
            state: RunState::Completed,
            ..
        })
    ));
    assert!(matches!(
        claim_handoff(tmp.path(), &ctx, &run_id),
        Err(HandoffError::AlreadyResolved {
            state: RunState::Completed,
            ..
        })
    ));
    assert!(matches!(
        load_review_evidence(tmp.path(), &ctx, &claimed.claim_receipt),
        Err(HandoffError::AlreadyResolved {
            state: RunState::Completed,
            ..
        })
    ));
    let late_dispatch = dispatch_handoff_notification_with_deps(
        tmp.path(),
        &ctx,
        &run_id,
        &W02ProtocolBackend,
        &mut clock,
        &host,
    )
    .expect("late dispatch returns existing intent without resending");
    assert!(!late_dispatch.dispatched_now);
    assert_eq!(host.invocation_count(), 1);

    assert_eq!(
        fs::read(run_dir_path(tmp.path(), &run_id).join(RESOLUTION_FILE)).expect("res"),
        res_before
    );
    assert_eq!(
        fs::read(run_dir_path(tmp.path(), &run_id).join(ACK_FILE)).expect("ack"),
        ack_before
    );
}

#[test]
fn path_safety_rejects_unexpected_files_orphan_receipt_non_dir_and_bad_run_id() {
    let ctx = origin_ctx();
    let host = MockHost::accepting();

    // Invalid run_id (Windows reserved device name / traversal / uppercase) rejected before writes.
    for bad in ["con", "nul.txt", "../escape", "UPPER-RUN", "run:stream"] {
        assert!(
            RunId::new(bad).is_err(),
            "'{bad}' must be rejected as RunId"
        );
    }

    // Non-directory base_path rejected.
    let tmp_file = ScopedTempDir::new("base-not-dir");
    let regular_file = tmp_file.path().join("not-a-dir");
    fs::write(&regular_file, b"hello").expect("write regular file");
    assert!(matches!(
        start_handoff(
            &regular_file,
            &ctx,
            HandoffStartOptions::new(SimulationScenario::Correct),
            &host
        ),
        Err(HandoffError::Notification(
            NotificationError::UnsafePath { .. }
        ))
    ));

    // Unexpected file in notification dir and orphan receipt.json rejected.
    let tmp = ScopedTempDir::new("notify-path-safety");
    let run_id = RunId::new("handoff-path-safe").expect("run_id");
    let _ = start_handoff(
        tmp.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_id.clone()),
        &host,
    )
    .expect("start");

    let rogue = notification_dir(tmp.path(), &run_id).join("unexpected.txt");
    fs::write(&rogue, b"rogue").expect("write rogue file");
    assert!(matches!(
        claim_handoff(tmp.path(), &ctx, &run_id),
        Err(HandoffError::Notification(
            NotificationError::CorruptRecord { .. }
        ))
    ));
    fs::remove_file(&rogue).expect("remove rogue");

    // Orphan receipt.json without intent.json rejected.
    fs::remove_file(intent_path(tmp.path(), &run_id)).expect("remove intent");
    assert!(receipt_path(tmp.path(), &run_id).is_file());
    assert!(matches!(
        claim_handoff(tmp.path(), &ctx, &run_id),
        Err(HandoffError::Notification(NotificationError::CorruptRecord { file, .. })) if file == RECEIPT_FILE
    ));
    assert!(!intent_path(tmp.path(), &run_id).exists());
    assert_eq!(INTENT_FILE, "intent.json");
}

#[test]
fn bilingual_guides_exist_match_sections_and_omit_cli_or_internal_history() {
    let en = fs::read_to_string(Path::new("docs/handoff.md")).expect("read docs/handoff.md");
    let zh =
        fs::read_to_string(Path::new("docs/handoff.zh-CN.md")).expect("read docs/handoff.zh-CN.md");

    assert!(!en.trim().is_empty());
    assert!(!zh.trim().is_empty());

    let en_headings: usize = en.lines().filter(|l| l.starts_with("## ")).count();
    let zh_headings: usize = zh.lines().filter(|l| l.starts_with("## ")).count();
    assert!(
        en_headings >= 6,
        "expected structured guide sections in English"
    );
    assert_eq!(
        en_headings, zh_headings,
        "English and Chinese guides must have matching sections"
    );

    for symbol in [
        "HostContext",
        "SessionUuid",
        "NotificationHost",
        "MockHost",
        "start_handoff",
        "claim_handoff",
        "load_review_evidence",
        "finish_handoff",
        "ClaimReceipt",
        "intent.json",
        "receipt.json",
    ] {
        assert!(en.contains(symbol), "docs/handoff.md missing '{symbol}'");
        assert!(
            zh.contains(symbol),
            "docs/handoff.zh-CN.md missing '{symbol}'"
        );
    }

    for forbidden in [
        "TASK-005",
        "W04-A",
        "W04-B",
        "AC01",
        "D:\\",
        "C:\\Users",
        "pairtern handoff",
        "pairtern claim",
        "pairtern finish",
    ] {
        assert!(
            !en.contains(forbidden),
            "docs/handoff.md must not contain '{forbidden}'"
        );
        assert!(
            !zh.contains(forbidden),
            "docs/handoff.zh-CN.md must not contain '{forbidden}'"
        );
    }
}

struct InterruptAtTickClock {
    inner: SyntheticClock,
    fail_at_tick: usize,
    ticks: usize,
}

impl InterruptAtTickClock {
    fn new(fail_at_tick: usize) -> Self {
        Self {
            inner: SyntheticClock::default(),
            fail_at_tick,
            ticks: 0,
        }
    }
}

impl SimulationClock for InterruptAtTickClock {
    fn next_timestamp(&mut self) -> Result<Timestamp, SimulationError> {
        self.ticks += 1;
        if self.ticks == self.fail_at_tick {
            return Err(SimulationError::Io {
                operation: "simulated interruption before intent",
                message: "interrupted at tick 4 before intent persistence".to_string(),
            });
        }
        self.inner.next_timestamp()
    }
}

#[test]
fn interrupted_start_before_intent_blocks_foreign_session_and_public_dispatch() {
    let tmp = ScopedTempDir::new("interrupt-before-intent");
    let ctx = origin_ctx();
    let wrong_uuid = foreign_uuid_ctx();
    assert_eq!(ctx.origin_thread_id(), wrong_uuid.origin_thread_id());
    assert_ne!(ctx.session_uuid(), wrong_uuid.session_uuid());

    let host = MockHost::accepting();
    let run_id = RunId::new("handoff-interrupt-tick4").expect("valid run_id");
    let mut interrupt_clock = InterruptAtTickClock::new(4);

    let start_err = start_handoff_with_deps(
        tmp.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_id.clone()),
        &W02ProtocolBackend,
        &mut interrupt_clock,
        &host,
    )
    .expect_err("interruption at tick 4 must abort before intent creation");
    assert!(matches!(
        start_err,
        HandoffError::Simulation(SimulationError::Io { .. })
    ));
    assert_eq!(host.invocation_count(), 0);
    assert!(artifact_path(tmp.path(), &run_id).is_file());
    assert!(!notification_dir(tmp.path(), &run_id).exists());
    assert!(!intent_path(tmp.path(), &run_id).exists());
    assert!(!receipt_path(tmp.path(), &run_id).exists());

    let mut run_entries_before: Vec<String> = fs::read_dir(run_dir_path(tmp.path(), &run_id))
        .expect("read run dir")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    run_entries_before.sort();
    assert_eq!(run_entries_before, vec![DELIVERY_FILE, RUN_FILE]);

    // Foreign session UUID sharing the same origin_thread_id must fail closed everywhere
    // with zero host calls, zero writes, and zero claims.
    assert!(matches!(
        dispatch_handoff_notification(tmp.path(), &wrong_uuid, &run_id, &host),
        Err(HandoffError::MissingHandoffIntent { .. })
    ));
    assert!(matches!(
        inspect_handoff_notification(tmp.path(), &wrong_uuid, &run_id),
        Err(HandoffError::MissingHandoffIntent { .. })
    ));
    assert!(matches!(
        claim_handoff(tmp.path(), &wrong_uuid, &run_id),
        Err(HandoffError::MissingHandoffIntent { .. })
    ));

    // Public dispatch with the original session must also fail closed (no auto-resume/retry).
    assert!(matches!(
        dispatch_handoff_notification(tmp.path(), &ctx, &run_id, &host),
        Err(HandoffError::MissingHandoffIntent { .. })
    ));
    assert!(matches!(
        inspect_handoff_notification(tmp.path(), &ctx, &run_id),
        Err(HandoffError::MissingHandoffIntent { .. })
    ));
    assert!(matches!(
        claim_handoff(tmp.path(), &ctx, &run_id),
        Err(HandoffError::MissingHandoffIntent { .. })
    ));

    assert_eq!(host.invocation_count(), 0);
    assert!(!notification_dir(tmp.path(), &run_id).exists());
    assert!(!intent_path(tmp.path(), &run_id).exists());
    assert!(!receipt_path(tmp.path(), &run_id).exists());
    assert!(!run_dir_path(tmp.path(), &run_id).join(CLAIM_FILE).exists());

    let mut run_entries_after: Vec<String> = fs::read_dir(run_dir_path(tmp.path(), &run_id))
        .expect("read run dir")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    run_entries_after.sort();
    assert_eq!(run_entries_after, vec![DELIVERY_FILE, RUN_FILE]);
}

#[test]
fn unexpected_receipt_collision_fails_closed_for_timeout_rejected_and_unknown() {
    let cases = [
        ("timeout", HostDispatchResult::Timeout { elapsed_ms: 5000 }),
        (
            "rejected",
            HostDispatchResult::Rejected {
                reason_code: SafeReasonCode::queue_rejected(),
                elapsed_ms: 15,
            },
        ),
        (
            "unknown",
            HostDispatchResult::Unknown {
                reason_code: SafeReasonCode::unknown(),
                elapsed_ms: 250,
            },
        ),
    ];

    for (label, host_result) in cases {
        let tmp = ScopedTempDir::new(&format!("receipt-collision-{label}"));
        let ctx = origin_ctx();
        let run_id = RunId::new(format!("handoff-collision-{label}")).expect("valid run_id");

        let base_owned = tmp.path().to_path_buf();
        let run_id_clone = run_id.clone();
        let written_receipt_bytes = Arc::new(Mutex::new(Vec::<u8>::new()));
        let written_ref = Arc::clone(&written_receipt_bytes);

        let host = MockHost::with_callback(host_result, move |_target, _event| {
            let intent_bytes = fs::read(intent_path(&base_owned, &run_id_clone))
                .expect("intent must exist during host callback");
            let persisted_intent: NotificationIntentRecord =
                serde_json::from_slice(&intent_bytes).expect("parse persisted intent");
            let mut clock = SyntheticClock::default();
            let forged_ts = clock.next_timestamp().expect("valid timestamp");
            let forged_receipt = NotificationReceiptRecord::from_dispatch_result(
                &persisted_intent,
                &HostDispatchResult::Accepted { elapsed_ms: 1 },
                forged_ts,
            );
            let mut bytes =
                serde_json::to_vec_pretty(&forged_receipt).expect("serialize colliding receipt");
            bytes.push(b'\n');
            fs::write(receipt_path(&base_owned, &run_id_clone), &bytes)
                .expect("write colliding receipt");
            *written_ref.lock().unwrap_or_else(|p| p.into_inner()) = bytes;
        });

        let err = start_handoff(
            tmp.path(),
            &ctx,
            HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_id.clone()),
            &host,
        )
        .expect_err("unexpected receipt collision must fail closed");
        assert!(
            matches!(
                err,
                HandoffError::RecordVerificationFailed {
                    stage: "notification_receipt",
                    ..
                }
            ),
            "{label}: expected RecordVerificationFailed at notification_receipt, got {err:?}"
        );
        assert_eq!(
            host.invocation_count(),
            1,
            "{label}: host must not be re-invoked"
        );

        // Colliding receipt and intent records must be preserved intact without overwriting.
        let expected_receipt_bytes = written_receipt_bytes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        assert!(!expected_receipt_bytes.is_empty());
        assert!(intent_path(tmp.path(), &run_id).is_file());
        assert_eq!(
            fs::read(receipt_path(tmp.path(), &run_id)).expect("read preserved receipt"),
            expected_receipt_bytes,
            "{label}: colliding receipt.json must not be overwritten"
        );
        assert_eq!(
            query_status(tmp.path(), &run_id).expect("status").state,
            RunState::AwaitingReview
        );

        // Subsequent public dispatch must not resend.
        let follow_up = dispatch_handoff_notification(tmp.path(), &ctx, &run_id, &host)
            .expect("follow-up dispatch observes existing records");
        assert!(!follow_up.dispatched_now);
        assert_eq!(host.invocation_count(), 1);
    }
}

#[test]
fn concurrent_claims_stress_80_rounds_exactly_one_grant_and_already_claimed_losers() {
    let ctx = origin_ctx();
    let rounds = 80usize;
    let workers = 6usize;

    for round in 0..rounds {
        let tmp = ScopedTempDir::new("claim-stress");
        let host = MockHost::accepting();
        let run_id = RunId::new(format!("handoff-claim-stress-{round:03}")).expect("valid run_id");

        let _ = start_handoff(
            tmp.path(),
            &ctx,
            HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_id.clone()),
            &host,
        )
        .expect("start_handoff succeeds");
        assert_eq!(host.invocation_count(), 1);

        let barrier = Arc::new(Barrier::new(workers));
        type ClaimOutcome = Result<(ClaimRecord, ClaimReceipt, RunStatus), HandoffError>;
        let results: Mutex<Vec<ClaimOutcome>> = Mutex::new(Vec::with_capacity(workers));

        thread::scope(|s| {
            for _ in 0..workers {
                let b = Arc::clone(&barrier);
                let base = tmp.path();
                let ctx_ref = &ctx;
                let run_ref = &run_id;
                let res_ref = &results;
                s.spawn(move || {
                    b.wait();
                    let outcome = claim_handoff(base, ctx_ref, run_ref)
                        .map(|g| (g.claim, g.claim_receipt, g.status));
                    res_ref
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push(outcome);
                });
            }
        });

        let outcomes = results.into_inner().expect("results lock");
        assert_eq!(outcomes.len(), workers);
        let mut winners = Vec::new();
        let mut losers = Vec::new();
        for outcome in outcomes {
            match outcome {
                Ok(grant) => winners.push(grant),
                Err(err) => losers.push(err),
            }
        }

        assert_eq!(
            winners.len(),
            1,
            "round {round}: expected exactly 1 claim grant, got {} winners and {} losers: {losers:?}",
            winners.len(),
            losers.len()
        );
        assert_eq!(losers.len(), workers - 1);
        for err in &losers {
            assert!(
                matches!(
                    err,
                    HandoffError::Protocol(ProtocolError::AlreadyClaimed { .. })
                ),
                "round {round}: expected AlreadyClaimed loser error, got {err:?}"
            );
        }

        let (winner_claim, winner_receipt, winner_status) = &winners[0];
        assert_eq!(winner_status.state, RunState::ReviewClaimed);
        assert!(winner_status.issues.is_empty());

        // Strict durable state verification.
        let persisted_claim_bytes =
            fs::read(run_dir_path(tmp.path(), &run_id).join(CLAIM_FILE)).expect("read claim.json");
        let persisted_claim: ClaimRecord =
            serde_json::from_slice(&persisted_claim_bytes).expect("parse persisted claim.json");
        assert_eq!(&persisted_claim, winner_claim);

        let mut run_entries: Vec<String> = fs::read_dir(run_dir_path(tmp.path(), &run_id))
            .expect("read run dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        run_entries.sort();
        assert_eq!(run_entries, vec![CLAIM_FILE, DELIVERY_FILE, RUN_FILE]);

        let durable_status = query_status(tmp.path(), &run_id).expect("query_status");
        assert_eq!(durable_status.state, RunState::ReviewClaimed);
        assert!(durable_status.issues.is_empty());

        let bundle = load_review_evidence(tmp.path(), &ctx, winner_receipt)
            .expect("winner claim receipt loads verified evidence");
        assert_eq!(bundle.run_id, run_id);
        assert_eq!(host.invocation_count(), 1);
    }
}

#[test]
fn concurrent_notification_publish_stress_80_rounds_no_transient_errors() {
    let ctx = origin_ctx();
    let rounds = 80usize;
    let workers = 6usize;

    for round in 0..rounds {
        let tmp = ScopedTempDir::new("notify-publish-stress");
        let run_id = RunId::new(format!("handoff-notify-stress-{round:03}")).expect("valid run_id");
        let barrier = Arc::new(Barrier::new(workers));
        let cb_barrier = Arc::clone(&barrier);
        let host = Arc::new(MockHost::with_callback(
            HostDispatchResult::Accepted { elapsed_ms: 4 },
            move |_target, _event| {
                // Release concurrent observers right as intent.json exists and receipt.json is about to publish.
                cb_barrier.wait();
            },
        ));

        let start_result: Mutex<Option<Result<(NotificationIntentRecord, bool), HandoffError>>> =
            Mutex::new(None);
        let observer_results: Mutex<Vec<Result<(NotificationIntentRecord, bool), HandoffError>>> =
            Mutex::new(Vec::with_capacity(workers - 1));

        thread::scope(|s| {
            // Worker 0 starts handoff and publishes intent.json then receipt.json.
            let base0 = tmp.path();
            let ctx0 = &ctx;
            let run0 = &run_id;
            let host0 = Arc::clone(&host);
            let start_ref = &start_result;
            s.spawn(move || {
                let res = start_handoff(
                    base0,
                    ctx0,
                    HandoffStartOptions::with_run_id(SimulationScenario::Correct, run0.clone()),
                    host0.as_ref(),
                )
                .map(|r| {
                    (
                        r.intent.clone(),
                        r.notification_dispatched && r.notification_accepted(),
                    )
                });
                *start_ref.lock().unwrap_or_else(|p| p.into_inner()) = Some(res);
            });

            // Workers 1..5 concurrently race public dispatch and inspection during receipt publish.
            for idx in 1..workers {
                let b = Arc::clone(&barrier);
                let base = tmp.path();
                let ctx_ref = &ctx;
                let run_ref = &run_id;
                let host_ref = Arc::clone(&host);
                let obs_ref = &observer_results;
                s.spawn(move || {
                    b.wait();
                    let res = if idx % 2 == 0 {
                        dispatch_handoff_notification(base, ctx_ref, run_ref, host_ref.as_ref())
                            .map(|r| (r.intent, r.dispatched_now))
                    } else {
                        inspect_handoff_notification(base, ctx_ref, run_ref)
                            .map(|r| (r.intent, false))
                    };
                    obs_ref.lock().unwrap_or_else(|p| p.into_inner()).push(res);
                });
            }
        });

        let (winner_intent, start_dispatched_and_accepted) = start_result
            .into_inner()
            .expect("start lock")
            .expect("start executed")
            .unwrap_or_else(|err| panic!("round {round}: start_handoff failed: {err}"));
        assert!(start_dispatched_and_accepted);
        assert_eq!(
            host.invocation_count(),
            1,
            "round {round}: host must be invoked exactly once"
        );

        let obs_outcomes = observer_results.into_inner().expect("observer lock");
        assert_eq!(obs_outcomes.len(), workers - 1);
        for obs in obs_outcomes {
            let (obs_intent, dispatched_now) = obs.unwrap_or_else(|err| {
                panic!("round {round}: concurrent notification observer failed: {err}")
            });
            assert!(!dispatched_now);
            assert_eq!(obs_intent, winner_intent);
        }

        // Strict durable state verification.
        let inspected = inspect_handoff_notification(tmp.path(), &ctx, &run_id)
            .expect("durable notification inspection succeeds");
        assert_eq!(inspected.intent, winner_intent);
        assert!(inspected.receipt.is_accepted());
        assert_eq!(inspected.status.state, RunState::AwaitingReview);
        assert!(inspected.status.issues.is_empty());

        let mut notify_entries: Vec<String> = fs::read_dir(notification_dir(tmp.path(), &run_id))
            .expect("read notification dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        notify_entries.sort();
        assert_eq!(notify_entries, vec![INTENT_FILE, RECEIPT_FILE]);

        let mut run_entries: Vec<String> = fs::read_dir(run_dir_path(tmp.path(), &run_id))
            .expect("read run dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        run_entries.sort();
        assert_eq!(run_entries, vec![DELIVERY_FILE, RUN_FILE]);
    }
}

#[test]
fn claim_rejects_inconsistent_run_directory_entries_without_writing_claim() {
    let ctx = origin_ctx();
    let host = MockHost::accepting();

    // Case 1: Preexisting unexpected.txt in run directory makes query_status Inconsistent;
    // claim_handoff must fail closed without granting or writing claim.json.
    let tmp_file = ScopedTempDir::new("claim-unexpected-file");
    let run_file = RunId::new("handoff-inconsistent-file").expect("valid run_id");
    let _ = start_handoff(
        tmp_file.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_file.clone()),
        &host,
    )
    .expect("start");
    let run_dir_1 = run_dir_path(tmp_file.path(), &run_file);
    fs::write(run_dir_1.join("unexpected.txt"), b"rogue").expect("plant unexpected.txt");

    let status_1 = query_status(tmp_file.path(), &run_file).expect("query_status");
    assert_eq!(status_1.state, RunState::Inconsistent);
    assert!(!status_1.issues.is_empty());

    let err_1 = claim_handoff(tmp_file.path(), &ctx, &run_file)
        .expect_err("claim_handoff must reject preexisting unexpected.txt");
    assert!(
        matches!(
            err_1,
            HandoffError::InvalidRunState {
                actual: RunState::Inconsistent,
                ..
            }
        ),
        "expected InvalidRunState(Inconsistent), got {err_1:?}"
    );
    assert!(
        !run_dir_1.join(CLAIM_FILE).exists(),
        "claim.json must not be created when run directory is inconsistent"
    );

    // Case 2: Unexpected subdirectory in run directory must fail closed without writing claim.json.
    let tmp_dir = ScopedTempDir::new("claim-unexpected-dir");
    let run_dir_id = RunId::new("handoff-inconsistent-dir").expect("valid run_id");
    let _ = start_handoff(
        tmp_dir.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_dir_id.clone()),
        &host,
    )
    .expect("start");
    let run_dir_2 = run_dir_path(tmp_dir.path(), &run_dir_id);
    fs::create_dir(run_dir_2.join("unexpected-subdir")).expect("plant unexpected subdir");
    let err_2 = claim_handoff(tmp_dir.path(), &ctx, &run_dir_id)
        .expect_err("claim_handoff must reject unexpected subdirectory");
    assert!(matches!(
        err_2,
        HandoffError::InvalidRunState {
            actual: RunState::Inconsistent,
            ..
        }
    ));
    assert!(!run_dir_2.join(CLAIM_FILE).exists());

    // Case 3: Spoofed temp filename and temp-named directory must both be rejected without writing claim.json.
    let tmp_spoof = ScopedTempDir::new("claim-spoofed-tmp");
    let run_spoof = RunId::new("handoff-inconsistent-tmp").expect("valid run_id");
    let _ = start_handoff(
        tmp_spoof.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_spoof.clone()),
        &host,
    )
    .expect("start");
    let run_dir_3 = run_dir_path(tmp_spoof.path(), &run_spoof);
    let spoofed_tmp = run_dir_3.join(".pairtern-tmp-claim.json.fixed");
    fs::write(&spoofed_tmp, b"spoof").expect("plant spoofed temp file");
    let err_3 = claim_handoff(tmp_spoof.path(), &ctx, &run_spoof)
        .expect_err("claim_handoff must reject spoofed temp filename");
    assert!(matches!(
        err_3,
        HandoffError::InvalidRunState {
            actual: RunState::Inconsistent,
            ..
        }
    ));
    assert!(!run_dir_3.join(CLAIM_FILE).exists());
    fs::remove_file(&spoofed_tmp).expect("remove spoofed temp file");

    let temp_named_dir = run_dir_3.join(".pairtern-tmp-claim.json.1234.0");
    fs::create_dir(&temp_named_dir).expect("plant temp-named dir");
    let err_4 = claim_handoff(tmp_spoof.path(), &ctx, &run_spoof)
        .expect_err("claim_handoff must reject directory masquerading as transient temp file");
    assert!(matches!(err_4, HandoffError::UnsafePath { .. }));
    assert!(!run_dir_3.join(CLAIM_FILE).exists());
    fs::remove_dir(&temp_named_dir).expect("remove temp-named dir");

    // Case 4: Inconsistency injected after claim mutation must still block grant.
    struct PlantUnexpectedAfterClaimBackend;

    impl ProtocolBackend for PlantUnexpectedAfterClaimBackend {
        fn create_run(
            &self,
            base_path: &Path,
            input: CreateRunInput,
        ) -> Result<RunRecord, ProtocolError> {
            W02ProtocolBackend.create_run(base_path, input)
        }

        fn record_delivery(
            &self,
            base_path: &Path,
            input: RecordDeliveryInput,
        ) -> Result<DeliveryReceipt, ProtocolError> {
            W02ProtocolBackend.record_delivery(base_path, input)
        }

        fn claim_delivery(
            &self,
            base_path: &Path,
            input: ClaimDeliveryInput,
        ) -> Result<ClaimRecord, ProtocolError> {
            let run_id = input.run_id.clone();
            let claim = W02ProtocolBackend.claim_delivery(base_path, input)?;
            fs::write(
                run_dir_path(base_path, &run_id).join("post-claim.txt"),
                b"rogue",
            )
            .expect("plant post-claim unexpected entry");
            Ok(claim)
        }

        fn record_resolution(
            &self,
            base_path: &Path,
            input: RecordResolutionInput,
        ) -> Result<ResolutionRecord, ProtocolError> {
            W02ProtocolBackend.record_resolution(base_path, input)
        }

        fn record_ack(
            &self,
            base_path: &Path,
            input: RecordAckInput,
        ) -> Result<AckRecord, ProtocolError> {
            W02ProtocolBackend.record_ack(base_path, input)
        }

        fn query_status(
            &self,
            base_path: &Path,
            run_id: &RunId,
        ) -> Result<RunStatus, ProtocolError> {
            W02ProtocolBackend.query_status(base_path, run_id)
        }
    }

    let tmp_post = ScopedTempDir::new("claim-post-mutation-inconsistent");
    let run_post = RunId::new("handoff-post-claim-inconsistent").expect("valid run_id");
    let _ = start_handoff(
        tmp_post.path(),
        &ctx,
        HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_post.clone()),
        &host,
    )
    .expect("start");
    let mut clock = SyntheticClock::default();
    let post_err = claim_handoff_with_deps(
        tmp_post.path(),
        &ctx,
        &run_post,
        &PlantUnexpectedAfterClaimBackend,
        &mut clock,
    )
    .expect_err("post-claim unexpected file must block grant");
    assert!(matches!(
        post_err,
        HandoffError::InvalidRunState {
            actual: RunState::Inconsistent,
            ..
        }
    ));
}

#[test]
fn receipt_collision_persists_fail_closed_across_stateless_reads_and_dispatch() {
    let cases = [
        ("timeout", HostDispatchResult::Timeout { elapsed_ms: 5000 }),
        (
            "rejected",
            HostDispatchResult::Rejected {
                reason_code: SafeReasonCode::queue_rejected(),
                elapsed_ms: 15,
            },
        ),
        (
            "unknown",
            HostDispatchResult::Unknown {
                reason_code: SafeReasonCode::unknown(),
                elapsed_ms: 250,
            },
        ),
    ];

    for (label, host_result) in cases {
        let tmp = ScopedTempDir::new(&format!("durable-receipt-collision-{label}"));
        let ctx = origin_ctx();
        let run_id =
            RunId::new(format!("handoff-durable-collision-{label}")).expect("valid run_id");

        let base_owned = tmp.path().to_path_buf();
        let run_id_clone = run_id.clone();
        let planted_receipt_bytes = Arc::new(Mutex::new(Vec::<u8>::new()));
        let planted_intent_bytes = Arc::new(Mutex::new(Vec::<u8>::new()));
        let receipt_ref = Arc::clone(&planted_receipt_bytes);
        let intent_ref = Arc::clone(&planted_intent_bytes);

        let host = MockHost::with_callback(host_result, move |_target, _event| {
            let intent_bytes = fs::read(intent_path(&base_owned, &run_id_clone))
                .expect("intent must exist before host callback");
            *intent_ref.lock().unwrap_or_else(|p| p.into_inner()) = intent_bytes.clone();
            let persisted_intent: NotificationIntentRecord =
                serde_json::from_slice(&intent_bytes).expect("parse persisted intent");
            let mut clock = SyntheticClock::default();
            let forged_ts = clock.next_timestamp().expect("valid timestamp");
            let forged_receipt = NotificationReceiptRecord::from_dispatch_result(
                &persisted_intent,
                &HostDispatchResult::Accepted { elapsed_ms: 1 },
                forged_ts,
            );
            let mut bytes =
                serde_json::to_vec_pretty(&forged_receipt).expect("serialize colliding receipt");
            bytes.push(b'\n');
            fs::write(receipt_path(&base_owned, &run_id_clone), &bytes)
                .expect("plant colliding accepted receipt");
            *receipt_ref.lock().unwrap_or_else(|p| p.into_inner()) = bytes;
        });

        let start_err = start_handoff(
            tmp.path(),
            &ctx,
            HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_id.clone()),
            &host,
        )
        .expect_err("start_handoff must fail closed on receipt collision");
        assert!(
            matches!(
                start_err,
                HandoffError::RecordVerificationFailed {
                    stage: "notification_receipt",
                    ..
                }
            ),
            "{label}: expected RecordVerificationFailed at notification_receipt, got {start_err:?}"
        );
        assert_eq!(host.invocation_count(), 1, "{label}: host called once");

        let expected_intent_bytes = planted_intent_bytes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let expected_receipt_bytes = planted_receipt_bytes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        assert!(!expected_intent_bytes.is_empty());
        assert!(!expected_receipt_bytes.is_empty());

        // Runs directory remains clean and untouched.
        let mut run_entries: Vec<String> = fs::read_dir(run_dir_path(tmp.path(), &run_id))
            .expect("read run dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        run_entries.sort();
        assert_eq!(run_entries, vec![DELIVERY_FILE, RUN_FILE]);
        let status = query_status(tmp.path(), &run_id).expect("query_status");
        assert_eq!(status.state, RunState::AwaitingReview);
        assert!(status.issues.is_empty());

        // Fresh stateless inspect must fail closed and never report accepted.
        let inspect_err = inspect_handoff_notification(tmp.path(), &ctx, &run_id)
            .expect_err("inspect must fail closed on durable receipt collision");
        assert!(
            matches!(
                inspect_err,
                HandoffError::RecordVerificationFailed {
                    stage: "notification_receipt",
                    ..
                }
            ),
            "{label}: expected inspect RecordVerificationFailed, got {inspect_err:?}"
        );

        // Fresh stateless public dispatch returns Ok without resending and never reports accepted.
        let dispatch_1 = dispatch_handoff_notification(tmp.path(), &ctx, &run_id, &host)
            .expect("public dispatch returns non-resending Ok on bound receipt collision");
        assert!(!dispatch_1.dispatched_now);
        assert_eq!(dispatch_1.receipt, NotificationReceiptState::MissingUnknown);
        assert!(!dispatch_1.receipt.is_accepted());
        assert!(dispatch_1.receipt.record().is_none());
        assert_eq!(host.invocation_count(), 1);

        let fresh_host = MockHost::accepting();
        let dispatch_2 = dispatch_handoff_notification(tmp.path(), &ctx, &run_id, &fresh_host)
            .expect("fresh stateless public dispatch must not resend or report accepted");
        assert!(!dispatch_2.dispatched_now);
        assert_eq!(dispatch_2.receipt, NotificationReceiptState::MissingUnknown);
        assert!(!dispatch_2.receipt.is_accepted());
        assert_eq!(fresh_host.invocation_count(), 0);
        assert_eq!(host.invocation_count(), 1);

        // Claiming under receipt collision also fails closed without writing claim.json.
        let claim_err = claim_handoff(tmp.path(), &ctx, &run_id)
            .expect_err("claim_handoff must fail closed on durable receipt collision");
        assert!(matches!(
            claim_err,
            HandoffError::RecordVerificationFailed {
                stage: "notification_receipt",
                ..
            }
        ));
        assert!(!run_dir_path(tmp.path(), &run_id).join(CLAIM_FILE).exists());

        // Foreign session UUID and origin thread remain strictly rejected.
        assert!(matches!(
            dispatch_handoff_notification(tmp.path(), &foreign_uuid_ctx(), &run_id, &fresh_host),
            Err(HandoffError::WrongOriginSessionUuid { .. })
        ));
        assert!(matches!(
            dispatch_handoff_notification(tmp.path(), &foreign_origin_ctx(), &run_id, &fresh_host),
            Err(HandoffError::WrongOriginThread { .. })
        ));
        assert_eq!(fresh_host.invocation_count(), 0);
        assert_eq!(host.invocation_count(), 1);

        // Original intent.json and colliding receipt.json bytes remain preserved untouched.
        assert_eq!(
            fs::read(intent_path(tmp.path(), &run_id)).expect("read intent"),
            expected_intent_bytes,
            "{label}: intent.json bytes must remain untouched"
        );
        assert_eq!(
            fs::read(receipt_path(tmp.path(), &run_id)).expect("read receipt"),
            expected_receipt_bytes,
            "{label}: colliding receipt.json bytes must remain untouched"
        );
    }
}
