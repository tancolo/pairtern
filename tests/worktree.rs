#![cfg(windows)]
#![forbid(unsafe_code)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use pairtern::native::worktree::{
    CHECK_UTF8_NONEMPTY_NO_NUL, CHECK_WORKTREE_STABLE, WORKTREE_SUMMARY_SCHEMA,
    WORKTREE_TASK_SCHEMA, WorktreeDeliverySummary, WorktreeTaskBinding, execute_worktree_with_deps,
    parse_worktree_request, verify_linked_worktree,
};
use pairtern::trusted::{OriginBinding, TransportObservation};
use pairtern::{
    DeliveryOutcome, ExternalReviewSubmission, NonEmptyText, ResolutionDecision, RunState,
    STORE_DIR_NAME, UntrustedDeliveryEvidence, claim_handoff, compute_sha256_digest, development,
    finish_handoff, generate_unique_run_id, inspect_handoff_notification, load_review_evidence,
};
use serde_json::{Value, json};

const ORIGIN_UUID: &str = "11111111-2222-4333-8444-555555555555";
const AGY_SESSION_UUID: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
const TEST_MODEL: &str = "gemini-4-neon-high";

static DIR_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempFixture {
    root: PathBuf,
}

impl TempFixture {
    fn new(label: &str) -> Self {
        let pid = std::process::id();
        let base = std::env::temp_dir();
        for _ in 0..256 {
            let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = base.join(format!("pairtern-wt-test-{label}-{pid}-{seq}"));
            if fs::create_dir(&candidate).is_ok() {
                return Self { root: candidate };
            }
        }
        panic!("failed to allocate unique temp directory");
    }

    fn path(&self) -> &Path {
        &self.root
    }

    fn create_disjoint_linked_worktree(&self) -> (PathBuf, PathBuf, PathBuf) {
        let store_base = self.root.join("store-base");
        let gitdir = self.root.join("main-git").join("worktrees").join("wt1");
        let worktree = self.root.join("linked-wt");
        fs::create_dir_all(&store_base).unwrap();
        fs::create_dir_all(&gitdir).unwrap();
        fs::create_dir_all(worktree.join("src")).unwrap();

        let gitdir_str = gitdir.to_str().unwrap().replace('\\', "/");
        fs::write(worktree.join(".git"), format!("gitdir: {gitdir_str}\n")).unwrap();
        let back_ptr = worktree.join(".git");
        fs::write(
            gitdir.join("gitdir"),
            format!("{}\n", back_ptr.to_str().unwrap().replace('\\', "/")),
        )
        .unwrap();
        fs::write(
            worktree.join("src").join("lib.rs"),
            "pub fn initial() -> u32 { 1 }\n",
        )
        .unwrap();

        (store_base, worktree, gitdir)
    }
}

impl Drop for TempFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn valid_ndjson_stream(cwd: &str, permission_mode: &str) -> String {
    let init = json!({
        "event": "init",
        "conversation_id": AGY_SESSION_UUID,
        "init": {
            "model": TEST_MODEL,
            "permission_mode": permission_mode,
            "cwd": cwd
        }
    })
    .to_string();
    let step_active = json!({
        "event": "step_update",
        "conversation_id": AGY_SESSION_UUID,
        "step_update": {
            "conversation_id": AGY_SESSION_UUID,
            "step_index": 1,
            "step_type": "tool",
            "state": "ACTIVE",
            "tool_name": "write_file",
            "call_id": "call-1"
        }
    })
    .to_string();
    let step_done = json!({
        "event": "step_update",
        "conversation_id": AGY_SESSION_UUID,
        "step_update": {
            "conversation_id": AGY_SESSION_UUID,
            "step_index": 1,
            "step_type": "tool",
            "state": "DONE",
            "tool_name": "write_file",
            "call_id": "call-1"
        }
    })
    .to_string();
    let result = json!({
        "event": "result",
        "conversation_id": AGY_SESSION_UUID,
        "result": {
            "conversation_id": AGY_SESSION_UUID,
            "status": "SUCCESS",
            "response": "SECRET_RAW_TRANSCRIPT_MARKER applied requested edit",
            "finished_reason": "stop",
            "usage": { "total_tokens": 123 }
        }
    })
    .to_string();
    format!("{init}\n{step_active}\n{step_done}\n{result}\n")
}

fn invoke_cli_worktree(cwd: &Path, args: &[&str], stdin_bytes: &[u8]) -> (i32, Value) {
    let missing_profile_home = cwd.join("nonexistent-home-no-profile");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pairtern"));
    cmd.current_dir(cwd)
        .arg("handoff")
        .args(args)
        .env_remove("CODEX_THREAD_ID")
        .env("USERPROFILE", &missing_profile_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().expect("spawn pairtern binary");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin_bytes)
        .expect("write stdin");
    let output = child.wait_with_output().expect("wait for pairtern binary");
    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8(output.stdout).expect("stdout UTF-8");
    let value: Value = serde_json::from_str(stdout.trim()).expect("single JSON object on stdout");
    (code, value)
}

#[test]
fn cli_rejects_invalid_requests_with_exit_2_before_profile_lookup() {
    let fx = TempFixture::new("cli-invalid");
    let store_base = fx.path().join("store");
    fs::create_dir(&store_base).unwrap();
    let valid_wt = fx.path().join("some-wt");
    let wt_str = valid_wt.to_str().unwrap();

    let invalid_payloads: Vec<Vec<u8>> = vec![
        b"".to_vec(),
        b"not json".to_vec(),
        b"[]".to_vec(),
        format!(r#"{{"worktree":{},"prompt":"hi","allowed":["src/lib.rs"]}}"#, json!(wt_str))
            .into_bytes(),
        format!(
            r#"{{"worktree":{},"prompt":"hi","allowed":["src/lib.rs"],"timeout_secs":60,"extra":1}}"#,
            json!(wt_str)
        )
        .into_bytes(),
        format!(
            r#"{{"worktree":{},"worktree":{},"prompt":"hi","allowed":["src/lib.rs"],"timeout_secs":60}}"#,
            json!(wt_str),
            json!(wt_str)
        )
        .into_bytes(),
        format!(
            r#"{{"worktree":{},"prompt":"hi","allowed":["src/lib.rs"],"timeout_secs":60.5}}"#,
            json!(wt_str)
        )
        .into_bytes(),
        json!({"worktree": wt_str, "prompt": "hi", "allowed": ["src/lib.rs"], "timeout_secs": 0})
            .to_string()
            .into_bytes(),
        json!({"worktree": wt_str, "prompt": "hi", "allowed": ["src/lib.rs"], "timeout_secs": 2701})
            .to_string()
            .into_bytes(),
        json!({"worktree": wt_str, "prompt": "   \n\t ", "allowed": ["src/lib.rs"], "timeout_secs": 60})
            .to_string()
            .into_bytes(),
        json!({"worktree": wt_str, "prompt": "hi", "allowed": [], "timeout_secs": 60})
            .to_string()
            .into_bytes(),
        json!({"worktree": wt_str, "prompt": "hi", "allowed": ["../escape.rs"], "timeout_secs": 60})
            .to_string()
            .into_bytes(),
        json!({"worktree": wt_str, "prompt": "hi", "allowed": ["/abs.rs"], "timeout_secs": 60})
            .to_string()
            .into_bytes(),
        json!({"worktree": wt_str, "prompt": "hi", "allowed": ["src\\lib.rs"], "timeout_secs": 60})
            .to_string()
            .into_bytes(),
        json!({"worktree": wt_str, "prompt": "hi", "allowed": [".git/HEAD"], "timeout_secs": 60})
            .to_string()
            .into_bytes(),
        json!({"worktree": wt_str, "prompt": "hi", "allowed": ["target/out.rs"], "timeout_secs": 60})
            .to_string()
            .into_bytes(),
        json!({"worktree": wt_str, "prompt": "hi", "allowed": [".local/cache.rs"], "timeout_secs": 60})
            .to_string()
            .into_bytes(),
        json!({"worktree": wt_str, "prompt": "hi", "allowed": ["src/lib.rs", "src/Lib.rs"], "timeout_secs": 60})
            .to_string()
            .into_bytes(),
        json!({"worktree": wt_str, "prompt": "hi", "allowed": ["src", "src/lib.rs"], "timeout_secs": 60})
            .to_string()
            .into_bytes(),
        json!({"worktree": "./relative-wt", "prompt": "hi", "allowed": ["src/lib.rs"], "timeout_secs": 60})
            .to_string()
            .into_bytes(),
        json!({"worktree": "C:\\", "prompt": "hi", "allowed": ["src/lib.rs"], "timeout_secs": 60})
            .to_string()
            .into_bytes(),
    ];

    for payload in invalid_payloads {
        let (code, val) = invoke_cli_worktree(&store_base, &["worktree"], &payload);
        assert_eq!(
            code,
            2,
            "expected exit 2 for payload: {}",
            String::from_utf8_lossy(&payload)
        );
        assert_eq!(val["ok"], false);
        assert_eq!(val["action"], "worktree");
        assert_eq!(val["diagnostic_code"], "invalid_request");
        assert!(!store_base.join(STORE_DIR_NAME).exists());
    }

    let (extra_code, extra_val) = invoke_cli_worktree(&store_base, &["worktree", "extra"], b"{}");
    assert_eq!(extra_code, 2);
    assert_eq!(extra_val["diagnostic_code"], "usage_invalid_arguments");
    assert!(!store_base.join(STORE_DIR_NAME).exists());
}

#[test]
fn verify_linked_worktree_rejects_overlap_main_repo_and_bad_gitdir() {
    let fx = TempFixture::new("verify-wt");
    let (store_base, worktree, gitdir) = fx.create_disjoint_linked_worktree();

    // Valid disjoint linked worktree passes.
    let verified = verify_linked_worktree(&store_base, &worktree).expect("valid linked worktree");
    assert!(verified.canonical_cwd.is_absolute());
    assert!(verified.baseline.files.contains_key("src/lib.rs"));

    // Overlap: same path, base inside worktree, worktree inside base.
    assert_eq!(
        verify_linked_worktree(&worktree, &worktree).unwrap_err(),
        "worktree_overlap"
    );
    let nested_store = worktree.join("nested-store");
    fs::create_dir(&nested_store).unwrap();
    assert_eq!(
        verify_linked_worktree(&nested_store, &worktree).unwrap_err(),
        "worktree_overlap"
    );
    fs::remove_dir(&nested_store).unwrap();
    assert_eq!(
        verify_linked_worktree(fx.path(), &worktree).unwrap_err(),
        "worktree_overlap"
    );

    // Main repo (.git directory instead of file) rejected.
    let main_repo = fx.path().join("main-repo");
    fs::create_dir_all(main_repo.join(".git")).unwrap();
    assert_eq!(
        verify_linked_worktree(&store_base, &main_repo).unwrap_err(),
        "worktree_not_linked"
    );

    // Missing .git file rejected.
    let plain_dir = fx.path().join("plain-dir");
    fs::create_dir(&plain_dir).unwrap();
    assert_eq!(
        verify_linked_worktree(&store_base, &plain_dir).unwrap_err(),
        "worktree_not_linked"
    );

    // Broken gitdir pointer rejected.
    let broken_wt = fx.path().join("broken-wt");
    fs::create_dir(&broken_wt).unwrap();
    fs::write(
        broken_wt.join(".git"),
        format!("gitdir: {}\n", fx.path().join("does-not-exist").display()),
    )
    .unwrap();
    assert_eq!(
        verify_linked_worktree(&store_base, &broken_wt).unwrap_err(),
        "worktree_not_linked"
    );

    // Back-pointer pointing to a different worktree rejected.
    let other_wt = fx.path().join("other-wt");
    fs::create_dir(&other_wt).unwrap();
    fs::write(
        other_wt.join(".git"),
        format!("gitdir: {}\n", gitdir.to_str().unwrap().replace('\\', "/")),
    )
    .unwrap();
    assert_eq!(
        verify_linked_worktree(&store_base, &other_wt).unwrap_err(),
        "worktree_not_linked"
    );
}

#[test]
fn snapshot_binds_dirty_and_untracked_files_and_excludes_root_caches() {
    let fx = TempFixture::new("snapshot");
    let (store_base, worktree, _gitdir) = fx.create_disjoint_linked_worktree();

    // Add pre-existing untracked/dirty file, nested target dir, and root target/.local caches.
    fs::write(worktree.join("untracked_notes.txt"), "dirty pre-existing\n").unwrap();
    fs::create_dir_all(worktree.join("src").join("target")).unwrap();
    fs::write(
        worktree.join("src").join("target").join("keep.rs"),
        "pub const X: u8 = 1;\n",
    )
    .unwrap();
    fs::create_dir_all(worktree.join("target").join("debug")).unwrap();
    fs::write(
        worktree.join("target").join("debug").join("artifact.bin"),
        b"\x00\xff\x01",
    )
    .unwrap();
    fs::create_dir_all(worktree.join(".local").join("cache")).unwrap();
    fs::write(
        worktree.join(".local").join("cache").join("tmp.dat"),
        b"\x00\x02",
    )
    .unwrap();

    let snap1 = verify_linked_worktree(&store_base, &worktree)
        .unwrap()
        .baseline;
    assert!(snap1.files.contains_key("src/lib.rs"));
    assert!(snap1.files.contains_key("untracked_notes.txt"));
    assert!(snap1.files.contains_key("src/target/keep.rs"));
    assert!(
        !snap1
            .files
            .keys()
            .any(|k| k == ".git" || k.starts_with(".git/"))
    );
    assert!(!snap1.files.keys().any(|k| k.starts_with("target/")));
    assert!(!snap1.files.keys().any(|k| k.starts_with(".local/")));

    // Mutating root target/ and .local/ does NOT change baseline digest.
    fs::write(
        worktree.join("target").join("debug").join("artifact.bin"),
        b"changed",
    )
    .unwrap();
    fs::write(
        worktree.join(".local").join("cache").join("tmp.dat"),
        b"changed2",
    )
    .unwrap();
    let snap2 = verify_linked_worktree(&store_base, &worktree)
        .unwrap()
        .baseline;
    assert_eq!(snap1.digest, snap2.digest);
    assert_eq!(snap1.files, snap2.files);

    // Mutating pre-existing untracked file DOES change baseline digest.
    fs::write(
        worktree.join("untracked_notes.txt"),
        "dirty pre-existing v2\n",
    )
    .unwrap();
    let snap3 = verify_linked_worktree(&store_base, &worktree)
        .unwrap()
        .baseline;
    assert_ne!(snap1.digest, snap3.digest);
}

#[test]
fn successful_worktree_execution_binds_task_verifies_changes_and_completes_handoff_loop() {
    let fx = TempFixture::new("e2e-success");
    let (store_base, worktree, _gitdir) = fx.create_disjoint_linked_worktree();
    fs::write(
        worktree.join("dirty_untracked.txt"),
        "pre-existing dirty state\n",
    )
    .unwrap();
    fs::create_dir_all(worktree.join("target")).unwrap();
    fs::write(worktree.join("target").join("cache.bin"), b"\x00\x01").unwrap();

    let before_lib_digest = compute_sha256_digest(b"pub fn initial() -> u32 { 1 }\n");
    let req_json = json!({
        "worktree": worktree.to_str().unwrap(),
        "prompt": "PRIVATE_USER_GOAL_MARKER update lib and add helper",
        "allowed": ["src/new_helper.rs", "src/lib.rs"],
        "timeout_secs": 120
    })
    .to_string();
    let req = parse_worktree_request(req_json.as_bytes()).expect("valid request");
    let origin = OriginBinding::resolve(Some(ORIGIN_UUID)).unwrap();
    let run_id = generate_unique_run_id().unwrap();

    let capture_calls = AtomicUsize::new(0);
    let send_calls = AtomicUsize::new(0);

    let updated_lib = "pub fn initial() -> u32 { 42 } // SECRET_SOURCE_MARKER\n";
    let added_helper = "pub fn helper() -> bool { true }\n";

    let report = execute_worktree_with_deps(
        &store_base,
        &origin,
        run_id.clone(),
        &req,
        TEST_MODEL,
        |cwd, worker_prompt, timeout_secs| {
            capture_calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(timeout_secs, 120);
            assert!(worker_prompt.contains("PRIVATE_USER_GOAL_MARKER"));
            assert!(worker_prompt.contains("src/lib.rs"));
            assert!(worker_prompt.contains("src/new_helper.rs"));

            fs::write(cwd.join("src").join("lib.rs"), updated_lib).unwrap();
            fs::write(cwd.join("src").join("new_helper.rs"), added_helper).unwrap();
            // Root target cache churn is ignored.
            fs::write(cwd.join("target").join("cache.bin"), b"\x00\x02\x03").unwrap();

            Ok(valid_ndjson_stream(cwd.to_str().unwrap(), "request-review"))
        },
        |queue_req| {
            send_calls.fetch_add(1, Ordering::SeqCst);
            let args = queue_req.arguments();
            assert_eq!(args[0], "queue");
            assert_eq!(args[2], ORIGIN_UUID);
            assert!(args[4].contains(development::TASK));
            assert!(args[4].contains(run_id.as_str()));
            assert!(!args[4].contains("PRIVATE_USER_GOAL_MARKER"));
            assert!(!args[4].contains("SECRET_SOURCE_MARKER"));
            assert!(!args[4].contains("SECRET_RAW_TRANSCRIPT_MARKER"));
            TransportObservation::CleanExit
        },
    )
    .unwrap_or_else(|e| {
        let st = pairtern::query_status(&store_base, &run_id);
        let sim = pairtern::trusted::start_with_transport(
            &store_base,
            &origin,
            pairtern::HandoffStartOptions::new(pairtern::SimulationScenario::Correct),
            |_| TransportObservation::CleanExit,
        );
        panic!("worktree execution failed: {e}; status={st:?}; sim={sim:?}");
    });

    assert_eq!(capture_calls.load(Ordering::SeqCst), 1);
    assert_eq!(send_calls.load(Ordering::SeqCst), 1);
    assert_eq!(report.delivery_outcome, DeliveryOutcome::Success);
    assert!(report.notification_accepted());
    assert_eq!(report.status.state, RunState::AwaitingReview);

    // Inspect -> Claim -> Evidence -> Finish using existing protocol APIs.
    let inspection = inspect_handoff_notification(&store_base, origin.context(), &run_id).unwrap();
    assert_eq!(inspection.status.state, RunState::AwaitingReview);

    let grant = claim_handoff(&store_base, origin.context(), &run_id).unwrap();
    let evidence =
        load_review_evidence(&store_base, origin.context(), &grant.claim_receipt).unwrap();

    // Verify canonical persisted task binding in original_task_criteria.
    let UntrustedDeliveryEvidence::Development(dev) = evidence.untrusted_evidence else {
        panic!("expected development delivery evidence");
    };
    let persisted_task: WorktreeTaskBinding =
        serde_json::from_str(&dev.prompt).expect("canonical task JSON");
    assert_eq!(persisted_task.schema, WORKTREE_TASK_SCHEMA);
    assert_eq!(
        persisted_task.allowed,
        vec!["src/lib.rs", "src/new_helper.rs"]
    );
    assert_eq!(persisted_task.timeout_secs, 120);
    assert_eq!(persisted_task.baseline_files, 2); // src/lib.rs + dirty_untracked.txt
    assert_eq!(
        persisted_task.prompt,
        "PRIVATE_USER_GOAL_MARKER update lib and add helper"
    );
    assert_eq!(
        compute_sha256_digest(dev.prompt.as_bytes()),
        evidence.original_task_criteria.input_digest
    );

    // Verify bounded host-generated JSON summary in Proposal.text.
    let proposal = dev
        .proposal
        .expect("success delivery should carry proposal");
    assert_eq!(proposal.model, TEST_MODEL);
    assert_eq!(proposal.total_tokens, Some(123));
    assert!(!proposal.text.contains("SECRET_RAW_TRANSCRIPT_MARKER"));
    assert!(!proposal.text.contains("SECRET_SOURCE_MARKER"));

    let summary: WorktreeDeliverySummary =
        serde_json::from_str(&proposal.text).expect("summary JSON");
    assert_eq!(summary.schema, WORKTREE_SUMMARY_SCHEMA);
    assert_eq!(summary.session, AGY_SESSION_UUID);
    assert_eq!(summary.model, TEST_MODEL);
    assert_eq!(summary.baseline_digest, persisted_task.baseline_digest);
    assert_ne!(summary.after_digest, summary.baseline_digest);
    assert!(summary.native_observation.untrusted_native_observation);
    assert!(!summary.native_observation.independent_proof);
    assert!(!summary.native_observation.claims_final_verification);
    assert_eq!(summary.changes.len(), 2);

    assert_eq!(summary.changes[0].path, "src/lib.rs");
    assert_eq!(summary.changes[0].kind, "modified");
    assert_eq!(
        summary.changes[0].before_sha256.as_deref(),
        Some(before_lib_digest.as_str())
    );
    assert_eq!(
        summary.changes[0].after_sha256,
        compute_sha256_digest(updated_lib.as_bytes()).as_str()
    );

    assert_eq!(summary.changes[1].path, "src/new_helper.rs");
    assert_eq!(summary.changes[1].kind, "added");
    assert_eq!(summary.changes[1].before_sha256, None);
    assert_eq!(
        summary.changes[1].after_sha256,
        compute_sha256_digest(added_helper.as_bytes()).as_str()
    );

    assert_eq!(summary.checks.len(), 2);
    assert_eq!(summary.checks[0].name, CHECK_UTF8_NONEMPTY_NO_NUL);
    assert!(summary.checks[0].passed);
    assert_eq!(summary.checks[1].name, CHECK_WORKTREE_STABLE);
    assert!(summary.checks[1].passed);

    let finished = finish_handoff(
        &store_base,
        origin.context(),
        ExternalReviewSubmission {
            claim_receipt: grant.claim_receipt,
            decision: ResolutionDecision::Accepted,
            reason: NonEmptyText::new("Verified summary hashes and worktree diff").unwrap(),
            evidence: NonEmptyText::new("Checked src/lib.rs and src/new_helper.rs").unwrap(),
        },
    )
    .unwrap();
    assert_eq!(finished.status.state, RunState::Completed);
}

#[test]
fn out_of_scope_change_records_safe_failure_delivery() {
    let fx = TempFixture::new("out-of-scope");
    let (store_base, worktree, _gitdir) = fx.create_disjoint_linked_worktree();
    let req = parse_worktree_request(
        json!({
            "worktree": worktree.to_str().unwrap(),
            "prompt": "edit only src/lib.rs",
            "allowed": ["src/lib.rs"],
            "timeout_secs": 60
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    let origin = OriginBinding::resolve(Some(ORIGIN_UUID)).unwrap();
    let run_id = generate_unique_run_id().unwrap();

    let report = execute_worktree_with_deps(
        &store_base,
        &origin,
        run_id.clone(),
        &req,
        TEST_MODEL,
        |cwd, _, _| {
            fs::write(cwd.join("src").join("lib.rs"), "pub fn ok() {}\n").unwrap();
            fs::write(
                cwd.join("src").join("unapproved.rs"),
                "pub fn sneaky() {}\n",
            )
            .unwrap();
            Ok(valid_ndjson_stream(cwd.to_str().unwrap(), "request-review"))
        },
        |_| TransportObservation::CleanExit,
    )
    .unwrap();

    assert_eq!(report.delivery_outcome, DeliveryOutcome::Failure);
    assert!(report.notification_accepted());
    assert_eq!(report.status.state, RunState::AwaitingExplanation);

    let grant = claim_handoff(&store_base, origin.context(), &run_id).unwrap();
    let evidence =
        load_review_evidence(&store_base, origin.context(), &grant.claim_receipt).unwrap();
    let UntrustedDeliveryEvidence::Development(dev) = evidence.untrusted_evidence else {
        panic!("expected development delivery");
    };
    assert!(dev.proposal.is_none());
    assert_eq!(dev.failure.as_deref(), Some("out_of_scope_change"));
    let details = dev
        .failure_details
        .expect("bounded failure details behind claim/evidence");
    assert_eq!(details.stage, "scope_check");
    assert_eq!(details.validated_session.as_deref(), Some(AGY_SESSION_UUID));
    assert_eq!(details.offending_paths, vec!["src/unapproved.rs"]);
    assert!(details.baseline_digest.is_some());
    assert!(details.observed_digest.is_some());

    // Failed delivery rejects Accepted and requires FailureExplained.
    assert!(
        finish_handoff(
            &store_base,
            origin.context(),
            ExternalReviewSubmission {
                claim_receipt: grant.claim_receipt.clone(),
                decision: ResolutionDecision::Accepted,
                reason: NonEmptyText::new("should reject").unwrap(),
                evidence: NonEmptyText::new("none").unwrap(),
            },
        )
        .is_err()
    );
    let finished = finish_handoff(
        &store_base,
        origin.context(),
        ExternalReviewSubmission {
            claim_receipt: grant.claim_receipt,
            decision: ResolutionDecision::FailureExplained,
            reason: NonEmptyText::new("Worker modified unapproved file").unwrap(),
            evidence: NonEmptyText::new("failure=out_of_scope_change").unwrap(),
        },
    )
    .unwrap();
    assert_eq!(finished.status.state, RunState::Completed);
}

#[test]
fn no_changes_and_deletions_record_safe_failure_delivery() {
    let origin = OriginBinding::resolve(Some(ORIGIN_UUID)).unwrap();

    // Case A: no changes at all.
    {
        let fx = TempFixture::new("no-changes");
        let (store_base, worktree, _gitdir) = fx.create_disjoint_linked_worktree();
        let req = parse_worktree_request(
            json!({
                "worktree": worktree.to_str().unwrap(),
                "prompt": "update src/lib.rs",
                "allowed": ["src/lib.rs"],
                "timeout_secs": 60
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        let run_id = generate_unique_run_id().unwrap();
        let report = execute_worktree_with_deps(
            &store_base,
            &origin,
            run_id.clone(),
            &req,
            TEST_MODEL,
            |cwd, _, _| Ok(valid_ndjson_stream(cwd.to_str().unwrap(), "request-review")),
            |_| TransportObservation::CleanExit,
        )
        .unwrap();
        assert_eq!(report.delivery_outcome, DeliveryOutcome::Failure);
        let grant = claim_handoff(&store_base, origin.context(), &run_id).unwrap();
        let ev = load_review_evidence(&store_base, origin.context(), &grant.claim_receipt).unwrap();
        let UntrustedDeliveryEvidence::Development(dev) = ev.untrusted_evidence else {
            panic!();
        };
        assert_eq!(dev.failure.as_deref(), Some("no_changes"));
    }

    // Case B: deleting an in-scope file is explicitly disallowed in MVP.
    {
        let fx = TempFixture::new("delete-disallowed");
        let (store_base, worktree, _gitdir) = fx.create_disjoint_linked_worktree();
        let req = parse_worktree_request(
            json!({
                "worktree": worktree.to_str().unwrap(),
                "prompt": "modify src/lib.rs",
                "allowed": ["src/lib.rs"],
                "timeout_secs": 60
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        let run_id = generate_unique_run_id().unwrap();
        let report = execute_worktree_with_deps(
            &store_base,
            &origin,
            run_id.clone(),
            &req,
            TEST_MODEL,
            |cwd, _, _| {
                fs::remove_file(cwd.join("src").join("lib.rs")).unwrap();
                Ok(valid_ndjson_stream(cwd.to_str().unwrap(), "request-review"))
            },
            |_| TransportObservation::CleanExit,
        )
        .unwrap();
        assert_eq!(report.delivery_outcome, DeliveryOutcome::Failure);
        let grant = claim_handoff(&store_base, origin.context(), &run_id).unwrap();
        let ev = load_review_evidence(&store_base, origin.context(), &grant.claim_receipt).unwrap();
        let UntrustedDeliveryEvidence::Development(dev) = ev.untrusted_evidence else {
            panic!();
        };
        assert_eq!(dev.failure.as_deref(), Some("deletions_not_allowed"));
    }
}

#[test]
fn content_check_rejects_empty_nul_and_invalid_utf8_changed_files() {
    let origin = OriginBinding::resolve(Some(ORIGIN_UUID)).unwrap();
    let bad_contents: [(&str, &[u8]); 3] = [
        ("empty", b""),
        ("nul-byte", b"pub fn a() {}\0\n"),
        ("invalid-utf8", &[0xff, 0xfe, 0x80, 0x81]),
    ];

    for (label, bytes) in bad_contents {
        let fx = TempFixture::new(label);
        let (store_base, worktree, _gitdir) = fx.create_disjoint_linked_worktree();
        let req = parse_worktree_request(
            json!({
                "worktree": worktree.to_str().unwrap(),
                "prompt": "edit src/lib.rs",
                "allowed": ["src/lib.rs"],
                "timeout_secs": 60
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        let run_id = generate_unique_run_id().unwrap();
        let report = execute_worktree_with_deps(
            &store_base,
            &origin,
            run_id.clone(),
            &req,
            TEST_MODEL,
            |cwd, _, _| {
                fs::write(cwd.join("src").join("lib.rs"), bytes).unwrap();
                Ok(valid_ndjson_stream(cwd.to_str().unwrap(), "request-review"))
            },
            |_| TransportObservation::CleanExit,
        )
        .unwrap();

        assert_eq!(
            report.delivery_outcome,
            DeliveryOutcome::Failure,
            "case '{label}' must fail"
        );
        let grant = claim_handoff(&store_base, origin.context(), &run_id).unwrap();
        let ev = load_review_evidence(&store_base, origin.context(), &grant.claim_receipt).unwrap();
        let UntrustedDeliveryEvidence::Development(dev) = ev.untrusted_evidence else {
            panic!();
        };
        assert!(dev.proposal.is_none());
        assert_eq!(dev.failure.as_deref(), Some("content_check_failed"));
    }
}

#[test]
fn duplicate_run_reservation_blocks_worker_and_stream_tampering_fails_safely() {
    let origin = OriginBinding::resolve(Some(ORIGIN_UUID)).unwrap();
    let fx = TempFixture::new("dup-and-stream");
    let (store_base, worktree, _gitdir) = fx.create_disjoint_linked_worktree();

    let req = parse_worktree_request(
        json!({
            "worktree": worktree.to_str().unwrap(),
            "prompt": "edit src/lib.rs",
            "allowed": ["src/lib.rs"],
            "timeout_secs": 60
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();

    // First run with tampered stream permission_mode ("auto" instead of "request-review")
    // records a safe failure delivery.
    let run_id = generate_unique_run_id().unwrap();
    let report = execute_worktree_with_deps(
        &store_base,
        &origin,
        run_id.clone(),
        &req,
        TEST_MODEL,
        |cwd, _, _| {
            fs::write(cwd.join("src").join("lib.rs"), "pub fn ok() -> u32 { 2 }\n").unwrap();
            Ok(valid_ndjson_stream(cwd.to_str().unwrap(), "auto"))
        },
        |_| TransportObservation::CleanExit,
    )
    .unwrap();
    assert_eq!(report.delivery_outcome, DeliveryOutcome::Failure);
    let grant = claim_handoff(&store_base, origin.context(), &run_id).unwrap();
    let ev = load_review_evidence(&store_base, origin.context(), &grant.claim_receipt).unwrap();
    let UntrustedDeliveryEvidence::Development(dev) = ev.untrusted_evidence else {
        panic!();
    };
    assert!(dev.proposal.is_none());
    assert_eq!(dev.failure.as_deref(), Some("provider_binding"));

    // Second attempt reusing the same run_id must fail reservation BEFORE running worker or send.
    let dup_capture_calls = AtomicUsize::new(0);
    let dup_send_calls = AtomicUsize::new(0);
    let dup_res = execute_worktree_with_deps(
        &store_base,
        &origin,
        run_id,
        &req,
        TEST_MODEL,
        |_, _, _| {
            dup_capture_calls.fetch_add(1, Ordering::SeqCst);
            panic!("worker must never run when exclusive reservation fails");
        },
        |_| {
            dup_send_calls.fetch_add(1, Ordering::SeqCst);
            panic!("notification must never send when exclusive reservation fails");
        },
    );
    assert!(dup_res.is_err());
    assert_eq!(dup_capture_calls.load(Ordering::SeqCst), 0);
    assert_eq!(dup_send_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn snapshot_only_fallback_stays_conservative_for_unverified_cache_files() {
    let origin = OriginBinding::resolve(Some(ORIGIN_UUID)).unwrap();
    let fx = TempFixture::new("fallback-conservative");
    let (store_base, worktree, _gitdir) = fx.create_disjoint_linked_worktree();
    let req = parse_worktree_request(
        json!({
            "worktree": worktree.to_str().unwrap(),
            "prompt": "edit src/lib.rs",
            "allowed": ["src/lib.rs"],
            "timeout_secs": 60
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    let run_id = generate_unique_run_id().unwrap();
    let report = execute_worktree_with_deps(
        &store_base,
        &origin,
        run_id.clone(),
        &req,
        TEST_MODEL,
        |cwd, _, _| {
            fs::write(cwd.join("src").join("lib.rs"), "pub fn ok() -> u32 { 2 }\n").unwrap();
            fs::create_dir_all(cwd.join("__pycache__")).unwrap();
            fs::write(cwd.join("__pycache__").join("unit.pyc"), b"\x00\x01").unwrap();
            Ok(valid_ndjson_stream(cwd.to_str().unwrap(), "request-review"))
        },
        |_| TransportObservation::CleanExit,
    )
    .unwrap();
    assert_eq!(report.delivery_outcome, DeliveryOutcome::Failure);
    let grant = claim_handoff(&store_base, origin.context(), &run_id).unwrap();
    let ev = load_review_evidence(&store_base, origin.context(), &grant.claim_receipt).unwrap();
    let UntrustedDeliveryEvidence::Development(dev) = ev.untrusted_evidence else {
        panic!();
    };
    assert!(dev.proposal.is_none());
    assert_eq!(dev.failure.as_deref(), Some("out_of_scope_change"));
}
