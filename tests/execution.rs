use pairtern::execution::{Evidence, ExecutionError, assess, prepare_success_notification_intent};
use pairtern::{
    DeliveryOutcome, DeliveryRecord, Digest, HostContext, MessageId, PROTOCOL_VERSION, RunId,
    RunRecord, SIMULATED_ORIGIN_THREAD_ID, TaskId, ThreadId, Timestamp,
    build_safe_notification_message, compute_event_id,
};

const WORKER_SESSION: &str = "11111111-2222-3333-4444-555555555555";
const OTHER_SESSION: &str = "99999999-8888-7777-6666-555555555555";
const ORIGIN_SESSION: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
const TEST_MODEL: &str = "agy-model-v1";
const TEST_CWD: &str = r"D:\work\repo";

fn init_line(session: &str, model: &str, cwd: &str) -> String {
    serde_json::json!({
        "event": "init",
        "conversation_id": session,
        "init": {
            "model": model,
            "cwd": cwd,
            "permission_mode": "request-review"
        }
    })
    .to_string()
}

fn result_line(session: &str, status: &str, response: &str) -> String {
    serde_json::json!({
        "event": "result",
        "result": {
            "conversation_id": session,
            "status": status,
            "response": response
        }
    })
    .to_string()
}

fn minimal_valid_ndjson() -> String {
    format!(
        "{}\n{}\n",
        init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
        result_line(WORKER_SESSION, "SUCCESS", "ok")
    )
}

fn base_evidence<'a>(
    ndjson: &'a str,
    allowed: &'a [&'a str],
    changed: &'a [&'a str],
    required: &'a [&'a str],
    checks: &'a [(&'a str, i32)],
) -> Evidence<'a> {
    Evidence {
        task: "task-m36-h3",
        origin: "origin-thread-1",
        session: WORKER_SESSION,
        model: TEST_MODEL,
        cwd: TEST_CWD,
        ndjson,
        exit_code: 0,
        timed_out: false,
        cancelled: false,
        stderr_anomaly: false,
        allowed,
        changed,
        required,
        checks,
    }
}

fn sample_run_and_delivery(
    outcome: DeliveryOutcome,
    origin_thread: &str,
) -> (RunRecord, DeliveryRecord) {
    let run_id = RunId::new("run-m36-001").unwrap();
    let task_id = TaskId::new("task-m36-h3").unwrap();
    let origin_thread_id = ThreadId::new(origin_thread).unwrap();
    let input_digest =
        Digest::new("sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
            .unwrap();
    let payload_digest =
        Digest::new("sha256:fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210")
            .unwrap();
    let run = RunRecord {
        version: PROTOCOL_VERSION,
        run_id: run_id.clone(),
        task_id: task_id.clone(),
        origin_thread_id: origin_thread_id.clone(),
        input_digest: input_digest.clone(),
        created_at: Timestamp::new("2026-12-30T10:00:00Z").unwrap(),
    };
    let delivery = DeliveryRecord {
        version: PROTOCOL_VERSION,
        run_id,
        task_id,
        origin_thread_id,
        input_digest,
        message_id: MessageId::new("msg-001").unwrap(),
        outcome,
        payload_digest,
        delivered_at: Timestamp::new("2026-12-30T10:05:00Z").unwrap(),
    };
    (run, delivery)
}

#[test]
fn assess_accepts_realistic_stream_deltas_parallel_tools_repaired_cmd_and_finished_reasons() {
    let allowed = &[
        "src/lib.rs",
        "src/execution.rs",
        "docs/development.zh-CN.md",
        ".gitignore",
    ];
    let changed = &[
        "src/execution.rs",
        "docs/development.zh-CN.md",
        ".gitignore",
    ];
    let required = &["fmt", "build", "test"];
    let checks = &[("fmt", 0), ("build", 0), ("test", 0), ("extra_lint", 0)];

    let lines = [
        init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": WORKER_SESSION,
                "step_index": 0,
                "state": "DONE",
                "step_type": "user_input",
                "text": "Implement offline execution assessment"
            }
        })
        .to_string(),
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": WORKER_SESSION,
                "step_index": 1,
                "state": "DONE",
                "step_type": "system_message",
                "status": "Planning implementation and reviewing earlier error notes"
            }
        })
        .to_string(),
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": WORKER_SESSION,
                "step_index": 2,
                "state": "ACTIVE",
                "step_type": "tool",
                "tool_name": "update_steps",
                "tool_info": {
                    "name": "update_steps",
                    "parameters": {
                        "steps": [{"title": "Fix failed compile error", "status": "failed"}]
                    }
                }
            }
        })
        .to_string(),
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": WORKER_SESSION,
                "step_index": 3,
                "state": "ACTIVE",
                "step_type": "tool",
                "tool_name": "arbitrary_provider_tool_xyz",
                "tool_info": {
                    "name": "arbitrary_provider_tool_xyz",
                    "parameters": {"cmd": "cargo test"}
                }
            }
        })
        .to_string(),
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": WORKER_SESSION,
                "step_index": 3,
                "state": "DONE",
                "step_type": "tool",
                "tool_name": "arbitrary_provider_tool_xyz",
                "tool_info": {
                    "name": "arbitrary_provider_tool_xyz",
                    "exit_code": 1,
                    "output": "exit code 1: intermediate build error repaired later"
                }
            }
        })
        .to_string(),
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": WORKER_SESSION,
                "step_index": 2,
                "state": "DONE",
                "step_type": "tool",
                "tool_name": "update_steps",
                "tool_info": {
                    "name": "update_steps",
                    "parameters": {}
                }
            }
        })
        .to_string(),
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": WORKER_SESSION,
                "step_index": 4,
                "state": "ACTIVE",
                "step_type": "agent_response",
                "delta": "Working on "
            }
        })
        .to_string(),
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": WORKER_SESSION,
                "step_index": 4,
                "state": "ACTIVE",
                "step_type": "agent_response",
                "delta": "the fix..."
            }
        })
        .to_string(),
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": WORKER_SESSION,
                "step_index": 4,
                "state": "DONE",
                "step_type": "agent_response",
                "text": "Done and ready for independent review."
            }
        })
        .to_string(),
        result_line(WORKER_SESSION, "SUCCESS", "ok"),
    ];
    let ndjson = format!("{}\r\n", lines.join("\r\n"));
    let evidence = base_evidence(&ndjson, allowed, changed, required, checks);
    assert_eq!(assess("task-m36-h3", "origin-thread-1", &evidence), Ok(()));

    // Also verify zero-step stream and every accepted finished_reason variant.
    let accepted_reasons = [
        None,
        Some(serde_json::Value::Null),
        Some(serde_json::json!("")),
        Some(serde_json::json!("stop")),
        Some(serde_json::json!("completed")),
        Some(serde_json::json!("end_turn")),
        Some(serde_json::json!("END_TURN")),
    ];
    for reason in accepted_reasons {
        let mut res = serde_json::json!({
            "conversation_id": WORKER_SESSION,
            "status": "SUCCESS",
            "response": "ok"
        });
        if let Some(val) = reason {
            res["finished_reason"] = val;
        }
        let stream = format!(
            "{}\n{}\n",
            init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
            serde_json::json!({"event": "result", "result": res})
        );
        let ev = base_evidence(&stream, allowed, changed, required, checks);
        assert_eq!(assess("task-m36-h3", "origin-thread-1", &ev), Ok(()));
    }
}

#[test]
fn assess_rejects_binding_session_model_and_cwd_mismatches() {
    let ndjson = minimal_valid_ndjson();
    let allowed = &["src/execution.rs"];
    let changed = &["src/execution.rs"];
    let required = &["test"];
    let checks = &[("test", 0)];

    let valid = base_evidence(&ndjson, allowed, changed, required, checks);
    assert!(matches!(
        assess("   ", "origin-thread-1", &valid),
        Err(ExecutionError::BlankField {
            field: "expected_task"
        })
    ));
    assert!(matches!(
        assess("task-m36-h3", "", &valid),
        Err(ExecutionError::BlankField {
            field: "expected_origin"
        })
    ));
    assert!(matches!(
        assess("other-task", "origin-thread-1", &valid),
        Err(ExecutionError::BindingMismatch { field: "task" })
    ));
    assert!(matches!(
        assess("task-m36-h3", "other-origin", &valid),
        Err(ExecutionError::BindingMismatch { field: "origin" })
    ));

    let mut nil_session = valid.clone();
    nil_session.session = "00000000-0000-0000-0000-000000000000";
    assert!(matches!(
        assess("task-m36-h3", "origin-thread-1", &nil_session),
        Err(ExecutionError::InvalidSessionUuid(_))
    ));

    let mut uppercase_session = valid.clone();
    uppercase_session.session = "11111111-2222-3333-4444-55555555555A";
    assert!(matches!(
        assess("task-m36-h3", "origin-thread-1", &uppercase_session),
        Err(ExecutionError::InvalidSessionUuid(_))
    ));

    let mut wrong_model = valid.clone();
    wrong_model.model = "different-model";
    assert!(matches!(
        assess("task-m36-h3", "origin-thread-1", &wrong_model),
        Err(ExecutionError::ModelMismatch { line: 1 })
    ));

    let mut wrong_cwd = valid.clone();
    wrong_cwd.cwd = r"D:\other\repo";
    assert!(matches!(
        assess("task-m36-h3", "origin-thread-1", &wrong_cwd),
        Err(ExecutionError::CwdMismatch { line: 1 })
    ));
}

#[test]
fn assess_rejects_host_process_anomalies_even_when_stream_reports_success() {
    let ndjson = minimal_valid_ndjson();
    let allowed = &["src/execution.rs"];
    let changed = &["src/execution.rs"];
    let required = &["test"];
    let checks = &[("test", 0)];
    let base = base_evidence(&ndjson, allowed, changed, required, checks);

    let mut timed_out = base.clone();
    timed_out.timed_out = true;
    assert_eq!(
        assess("task-m36-h3", "origin-thread-1", &timed_out),
        Err(ExecutionError::ProcessTimedOut)
    );

    let mut cancelled = base.clone();
    cancelled.cancelled = true;
    assert_eq!(
        assess("task-m36-h3", "origin-thread-1", &cancelled),
        Err(ExecutionError::ProcessCancelled)
    );

    let mut stderr_anomaly = base.clone();
    stderr_anomaly.stderr_anomaly = true;
    assert_eq!(
        assess("task-m36-h3", "origin-thread-1", &stderr_anomaly),
        Err(ExecutionError::StderrAnomaly)
    );

    let mut nonzero = base.clone();
    nonzero.exit_code = 1;
    assert_eq!(
        assess("task-m36-h3", "origin-thread-1", &nonzero),
        Err(ExecutionError::NonZeroExitCode { exit_code: 1 })
    );
}

#[test]
fn assess_enforces_exact_safe_repo_relative_paths_and_scope_subset() {
    let ndjson = minimal_valid_ndjson();
    let required = &["test"];
    let checks = &[("test", 0)];

    // Empty allowed / empty changed
    let ev_empty_allowed = base_evidence(&ndjson, &[], &["src/execution.rs"], required, checks);
    assert_eq!(
        assess("task-m36-h3", "origin-thread-1", &ev_empty_allowed),
        Err(ExecutionError::EmptyAllowedScope)
    );

    let ev_empty_changed = base_evidence(&ndjson, &["src/execution.rs"], &[], required, checks);
    assert_eq!(
        assess("task-m36-h3", "origin-thread-1", &ev_empty_changed),
        Err(ExecutionError::EmptyChangedPaths)
    );

    // Out of scope
    let ev_oos = base_evidence(
        &ndjson,
        &["src/execution.rs"],
        &["src/other.rs"],
        required,
        checks,
    );
    assert_eq!(
        assess("task-m36-h3", "origin-thread-1", &ev_oos),
        Err(ExecutionError::ChangedPathOutOfScope)
    );

    // Duplicates in allowed and changed
    let ev_dup_allowed = base_evidence(
        &ndjson,
        &["src/execution.rs", "src/execution.rs"],
        &["src/execution.rs"],
        required,
        checks,
    );
    assert_eq!(
        assess("task-m36-h3", "origin-thread-1", &ev_dup_allowed),
        Err(ExecutionError::DuplicatePath { list: "allowed" })
    );

    let ev_dup_changed = base_evidence(
        &ndjson,
        &["src/execution.rs"],
        &["src/execution.rs", "src/execution.rs"],
        required,
        checks,
    );
    assert_eq!(
        assess("task-m36-h3", "origin-thread-1", &ev_dup_changed),
        Err(ExecutionError::DuplicatePath { list: "changed" })
    );

    // Unsafe paths (traversal, absolute, drive, backslashes, .git, trailing dot/space)
    let unsafe_paths = [
        "../outside.rs",
        "src/../src/execution.rs",
        "./src/execution.rs",
        "/src/execution.rs",
        "C:/repo/src/execution.rs",
        "C:src/execution.rs",
        r"src\execution.rs",
        ".git",
        ".git/config",
        ".GIT/HEAD",
        "sub/.git/hooks/pre-commit",
        "src//execution.rs",
        "src/execution.rs/",
        "src/execution.rs.",
        "src/execution.rs ",
        "src/execution.rs:ads",
    ];
    for bad in unsafe_paths {
        let allowed = [bad];
        let changed = [bad];
        let ev = base_evidence(&ndjson, &allowed, &changed, required, checks);
        assert_eq!(
            assess("task-m36-h3", "origin-thread-1", &ev),
            Err(ExecutionError::UnsafePath { list: "allowed" }),
            "expected unsafe path rejection for {bad:?}"
        );
    }
}

#[test]
fn assess_enforces_independent_checks_and_never_infers_from_model_text() {
    let ndjson = format!(
        "{}\n{}\n",
        init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
        result_line(
            WORKER_SESSION,
            "SUCCESS",
            "All checks passed: fmt=0 build=0 test=0"
        )
    );
    let allowed = &["src/execution.rs"];
    let changed = &["src/execution.rs"];

    // Empty required checks
    let ev_empty_req = base_evidence(&ndjson, allowed, changed, &[], &[("test", 0)]);
    assert_eq!(
        assess("task-m36-h3", "origin-thread-1", &ev_empty_req),
        Err(ExecutionError::EmptyRequiredChecks)
    );

    // Missing required check despite model prose claiming success
    let ev_missing = base_evidence(
        &ndjson,
        allowed,
        changed,
        &["fmt", "build", "test"],
        &[("fmt", 0), ("build", 0)],
    );
    assert_eq!(
        assess("task-m36-h3", "origin-thread-1", &ev_missing),
        Err(ExecutionError::MissingRequiredCheck)
    );

    // Failed required check
    let ev_failed_req = base_evidence(
        &ndjson,
        allowed,
        changed,
        &["fmt", "test"],
        &[("fmt", 0), ("test", 101)],
    );
    assert_eq!(
        assess("task-m36-h3", "origin-thread-1", &ev_failed_req),
        Err(ExecutionError::FailedCheck { exit_code: 101 })
    );

    // Failed extra (non-required) check must still fail assessment
    let ev_failed_extra = base_evidence(
        &ndjson,
        allowed,
        changed,
        &["test"],
        &[("test", 0), ("clippy", 1)],
    );
    assert_eq!(
        assess("task-m36-h3", "origin-thread-1", &ev_failed_extra),
        Err(ExecutionError::FailedCheck { exit_code: 1 })
    );

    // Duplicate check evidence
    let ev_dup_check = base_evidence(
        &ndjson,
        allowed,
        changed,
        &["test"],
        &[("test", 0), ("test", 0)],
    );
    assert_eq!(
        assess("task-m36-h3", "origin-thread-1", &ev_dup_check),
        Err(ExecutionError::DuplicateCheckName { list: "checks" })
    );

    // Duplicate required check
    let ev_dup_req = base_evidence(&ndjson, allowed, changed, &["test", "test"], &[("test", 0)]);
    assert_eq!(
        assess("task-m36-h3", "origin-thread-1", &ev_dup_req),
        Err(ExecutionError::DuplicateCheckName { list: "required" })
    );
}

#[test]
fn assess_rejects_stream_envelope_session_terminal_and_finished_reason_anomalies() {
    let allowed = &["src/execution.rs"];
    let changed = &["src/execution.rs"];
    let required = &["test"];
    let checks = &[("test", 0)];

    // Empty NDJSON
    assert_eq!(
        assess(
            "task-m36-h3",
            "origin-thread-1",
            &base_evidence("", allowed, changed, required, checks)
        ),
        Err(ExecutionError::EmptyNdjson)
    );

    // Duplicate JSON key smuggling in result
    let dup_key = format!(
        "{}\n{{\"event\":\"result\",\"result\":{{\"conversation_id\":\"{WORKER_SESSION}\",\"status\":\"FAILED\",\"status\":\"SUCCESS\",\"response\":\"ok\"}}}}\n",
        init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD)
    );
    assert_eq!(
        assess(
            "task-m36-h3",
            "origin-thread-1",
            &base_evidence(&dup_key, allowed, changed, required, checks)
        ),
        Err(ExecutionError::MalformedNdjsonLine { line: 2 })
    );

    // Unknown envelope event
    let unknown_env = format!(
        "{}\n{{\"event\":\"debug\",\"payload\":{{}}}}\n{}\n",
        init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
        result_line(WORKER_SESSION, "SUCCESS", "ok")
    );
    assert_eq!(
        assess(
            "task-m36-h3",
            "origin-thread-1",
            &base_evidence(&unknown_env, allowed, changed, required, checks)
        ),
        Err(ExecutionError::UnknownEnvelope { line: 2 })
    );

    // Explicit stream error event
    let error_event = format!(
        "{}\n{{\"event\":\"error\",\"error\":{{\"message\":\"boom\"}}}}\n{}\n",
        init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
        result_line(WORKER_SESSION, "SUCCESS", "ok")
    );
    assert_eq!(
        assess(
            "task-m36-h3",
            "origin-thread-1",
            &base_evidence(&error_event, allowed, changed, required, checks)
        ),
        Err(ExecutionError::StreamErrorEvent { line: 2 })
    );

    // Missing init
    let missing_init = format!("{}\n", result_line(WORKER_SESSION, "SUCCESS", "ok"));
    assert_eq!(
        assess(
            "task-m36-h3",
            "origin-thread-1",
            &base_evidence(&missing_init, allowed, changed, required, checks)
        ),
        Err(ExecutionError::MissingInit)
    );

    // Duplicate init
    let dup_init = format!(
        "{}\n{}\n{}\n",
        init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
        init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
        result_line(WORKER_SESSION, "SUCCESS", "ok")
    );
    assert_eq!(
        assess(
            "task-m36-h3",
            "origin-thread-1",
            &base_evidence(&dup_init, allowed, changed, required, checks)
        ),
        Err(ExecutionError::DuplicateInit { line: 2 })
    );

    // Missing terminal result
    let missing_result = format!("{}\n", init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD));
    assert_eq!(
        assess(
            "task-m36-h3",
            "origin-thread-1",
            &base_evidence(&missing_result, allowed, changed, required, checks)
        ),
        Err(ExecutionError::MissingResult)
    );

    // Duplicate terminal result
    let dup_result = format!(
        "{}\n{}\n{}\n",
        init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
        result_line(WORKER_SESSION, "SUCCESS", "ok"),
        result_line(WORKER_SESSION, "SUCCESS", "ok")
    );
    assert_eq!(
        assess(
            "task-m36-h3",
            "origin-thread-1",
            &base_evidence(&dup_result, allowed, changed, required, checks)
        ),
        Err(ExecutionError::DuplicateResult { line: 3 })
    );

    // Post-terminal event after result
    let post_terminal = format!(
        "{}\n{}\n{}\n",
        init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
        result_line(WORKER_SESSION, "SUCCESS", "ok"),
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": WORKER_SESSION,
                "step_index": 9,
                "state": "DONE",
                "step_type": "system_message"
            }
        })
    );
    assert_eq!(
        assess(
            "task-m36-h3",
            "origin-thread-1",
            &base_evidence(&post_terminal, allowed, changed, required, checks)
        ),
        Err(ExecutionError::PostTerminalEvent { line: 3 })
    );

    // Session mismatch on init, step_update, and result
    let mismatch_init = format!(
        "{}\n{}\n",
        init_line(OTHER_SESSION, TEST_MODEL, TEST_CWD),
        result_line(WORKER_SESSION, "SUCCESS", "ok")
    );
    assert_eq!(
        assess(
            "task-m36-h3",
            "origin-thread-1",
            &base_evidence(&mismatch_init, allowed, changed, required, checks)
        ),
        Err(ExecutionError::SessionMismatch { line: 1 })
    );

    let mismatch_step = format!(
        "{}\n{}\n{}\n",
        init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": OTHER_SESSION,
                "step_index": 1,
                "state": "DONE",
                "step_type": "user_input"
            }
        }),
        result_line(WORKER_SESSION, "SUCCESS", "ok")
    );
    assert_eq!(
        assess(
            "task-m36-h3",
            "origin-thread-1",
            &base_evidence(&mismatch_step, allowed, changed, required, checks)
        ),
        Err(ExecutionError::SessionMismatch { line: 2 })
    );

    let mismatch_result = format!(
        "{}\n{}\n",
        init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
        result_line(OTHER_SESSION, "SUCCESS", "ok")
    );
    assert_eq!(
        assess(
            "task-m36-h3",
            "origin-thread-1",
            &base_evidence(&mismatch_result, allowed, changed, required, checks)
        ),
        Err(ExecutionError::SessionMismatch { line: 2 })
    );

    // Timeout flagged in result payload even with status=SUCCESS
    let result_timed_out = format!(
        "{}\n{}\n",
        init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
        serde_json::json!({
            "event": "result",
            "result": {
                "conversation_id": WORKER_SESSION,
                "status": "SUCCESS",
                "timed_out": true,
                "response": "ok"
            }
        })
    );
    assert_eq!(
        assess(
            "task-m36-h3",
            "origin-thread-1",
            &base_evidence(&result_timed_out, allowed, changed, required, checks)
        ),
        Err(ExecutionError::NonSuccessResultStatus { line: 2 })
    );

    // Unacceptable finished_reason
    let bad_reason = format!(
        "{}\n{}\n",
        init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
        serde_json::json!({
            "event": "result",
            "result": {
                "conversation_id": WORKER_SESSION,
                "status": "SUCCESS",
                "finished_reason": "max_tokens",
                "response": "ok"
            }
        })
    );
    assert_eq!(
        assess(
            "task-m36-h3",
            "origin-thread-1",
            &base_evidence(&bad_reason, allowed, changed, required, checks)
        ),
        Err(ExecutionError::InvalidFinishedReason { line: 2 })
    );
}

#[test]
fn assess_rejects_tool_pairing_unfinished_denied_and_tool_error_anomalies() {
    let allowed = &["src/execution.rs"];
    let changed = &["src/execution.rs"];
    let required = &["test"];
    let checks = &[("test", 0)];

    // Unpaired tool DONE without prior ACTIVE
    let unpaired_done = format!(
        "{}\n{}\n{}\n",
        init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": WORKER_SESSION,
                "step_index": 2,
                "state": "DONE",
                "step_type": "tool",
                "tool_name": "edit_file"
            }
        }),
        result_line(WORKER_SESSION, "SUCCESS", "ok")
    );
    assert_eq!(
        assess(
            "task-m36-h3",
            "origin-thread-1",
            &base_evidence(&unpaired_done, allowed, changed, required, checks)
        ),
        Err(ExecutionError::UnpairedToolDone {
            line: 2,
            step_index: 2
        })
    );

    // Unfinished tool ACTIVE at result
    let unfinished_tool = format!(
        "{}\n{}\n{}\n",
        init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": WORKER_SESSION,
                "step_index": 5,
                "state": "ACTIVE",
                "step_type": "tool",
                "tool_name": "edit_file",
                "tool_info": {"name": "edit_file", "parameters": {}}
            }
        }),
        result_line(WORKER_SESSION, "SUCCESS", "ok")
    );
    assert_eq!(
        assess(
            "task-m36-h3",
            "origin-thread-1",
            &base_evidence(&unfinished_tool, allowed, changed, required, checks)
        ),
        Err(ExecutionError::UnfinishedStep { step_index: 5 })
    );

    // Tool identity mismatch between ACTIVE and DONE
    let identity_mismatch = format!(
        "{}\n{}\n{}\n{}\n",
        init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": WORKER_SESSION,
                "step_index": 2,
                "state": "ACTIVE",
                "step_type": "tool",
                "tool_name": "read_file"
            }
        }),
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": WORKER_SESSION,
                "step_index": 2,
                "state": "DONE",
                "step_type": "tool",
                "tool_name": "write_file"
            }
        }),
        result_line(WORKER_SESSION, "SUCCESS", "ok")
    );
    assert_eq!(
        assess(
            "task-m36-h3",
            "origin-thread-1",
            &base_evidence(&identity_mismatch, allowed, changed, required, checks)
        ),
        Err(ExecutionError::ToolIdentityMismatch {
            line: 3,
            step_index: 2
        })
    );

    // Tool permission denied
    let denied_tool = format!(
        "{}\n{}\n{}\n{}\n",
        init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": WORKER_SESSION,
                "step_index": 3,
                "state": "ACTIVE",
                "step_type": "tool",
                "tool_name": "run_command"
            }
        }),
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": WORKER_SESSION,
                "step_index": 3,
                "state": "DONE",
                "step_type": "tool",
                "tool_name": "run_command",
                "tool_info": {
                    "name": "run_command",
                    "denied": true
                }
            }
        }),
        result_line(WORKER_SESSION, "SUCCESS", "ok")
    );
    assert_eq!(
        assess(
            "task-m36-h3",
            "origin-thread-1",
            &base_evidence(&denied_tool, allowed, changed, required, checks)
        ),
        Err(ExecutionError::StepError {
            line: 3,
            step_index: 3
        })
    );

    // Tool error field inside tool_info
    let tool_error = format!(
        "{}\n{}\n{}\n{}\n",
        init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": WORKER_SESSION,
                "step_index": 4,
                "state": "ACTIVE",
                "step_type": "tool",
                "tool_name": "edit_file"
            }
        }),
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": WORKER_SESSION,
                "step_index": 4,
                "state": "DONE",
                "step_type": "tool",
                "tool_name": "edit_file",
                "tool_info": {
                    "name": "edit_file",
                    "error": "target not found"
                }
            }
        }),
        result_line(WORKER_SESSION, "SUCCESS", "ok")
    );
    assert_eq!(
        assess(
            "task-m36-h3",
            "origin-thread-1",
            &base_evidence(&tool_error, allowed, changed, required, checks)
        ),
        Err(ExecutionError::StepError {
            line: 3,
            step_index: 4
        })
    );
}

#[test]
fn assess_errors_never_echo_model_content() {
    let canary = "SECRET_MODEL_CANARY_948271";
    let allowed = &["src/execution.rs"];
    let changed = &["src/execution.rs"];
    let required = &["test"];
    let checks = &[("test", 0)];

    let bad_streams = [
        format!("not-json {canary}\n"),
        format!(
            "{}\n{{\"event\":\"{canary}\"}}\n",
            init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD)
        ),
        format!(
            "{}\n{}\n",
            init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
            serde_json::json!({
                "event": "error",
                "error": canary
            })
        ),
        format!(
            "{}\n{}\n{}\n",
            init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
            serde_json::json!({
                "event": "step_update",
                "step_update": {
                    "conversation_id": WORKER_SESSION,
                    "step_index": 1,
                    "state": "ACTIVE",
                    "step_type": "tool",
                    "tool_name": canary,
                    "tool_info": {"name": canary, "error": canary}
                }
            }),
            result_line(WORKER_SESSION, "SUCCESS", canary)
        ),
        format!(
            "{}\n{}\n",
            init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
            serde_json::json!({
                "event": "result",
                "result": {
                    "conversation_id": WORKER_SESSION,
                    "status": "FAILED",
                    "finished_reason": canary,
                    "response": canary
                }
            })
        ),
    ];

    for stream in bad_streams {
        let ev = base_evidence(&stream, allowed, changed, required, checks);
        let err = assess("task-m36-h3", "origin-thread-1", &ev).unwrap_err();
        assert!(
            !err.to_string().contains(canary),
            "Display leaked model content: {err}"
        );
        assert!(
            !format!("{err:?}").contains(canary),
            "Debug leaked model content: {err:?}"
        );
    }
}

#[test]
fn bridge_prepares_validated_success_notification_intent() {
    let (run, delivery) = sample_run_and_delivery(DeliveryOutcome::Success, "origin-thread-1");
    let host_ctx = HostContext::new(ORIGIN_SESSION, "origin-thread-1").unwrap();
    let created_at = Timestamp::new("2026-12-30T10:06:00Z").unwrap();

    let ndjson = minimal_valid_ndjson();
    let allowed = &["src/execution.rs"];
    let changed = &["src/execution.rs"];
    let required = &["fmt", "build", "test"];
    let checks = &[("fmt", 0), ("build", 0), ("test", 0)];
    let evidence = base_evidence(&ndjson, allowed, changed, required, checks);

    let intent = prepare_success_notification_intent(
        &run,
        &delivery,
        &host_ctx,
        created_at.clone(),
        &evidence,
    )
    .expect("valid success execution must produce a validated NotificationIntentRecord");

    assert_eq!(intent.validate_against(&run, &delivery), Ok(()));
    assert_eq!(intent.delivery_outcome, DeliveryOutcome::Success);
    assert_eq!(intent.run_id, run.run_id);
    assert_eq!(intent.task_id, run.task_id);
    assert_eq!(intent.origin_thread_id, run.origin_thread_id);
    assert_eq!(intent.origin_session_uuid, *host_ctx.session_uuid());
    assert_eq!(intent.created_at, created_at);

    let expected_event_id = compute_event_id(&run, &delivery, host_ctx.session_uuid());
    assert_eq!(intent.event_id, expected_event_id);
    let expected_message = build_safe_notification_message(
        &expected_event_id,
        &run.run_id,
        &run.task_id,
        &delivery.message_id,
    )
    .unwrap();
    assert_eq!(intent.message, expected_message);
}

#[test]
fn bridge_rejects_invalid_records_wrong_origin_failure_delivery_and_bad_evidence() {
    let ndjson = minimal_valid_ndjson();
    let allowed = &["src/execution.rs"];
    let changed = &["src/execution.rs"];
    let required = &["test"];
    let checks = &[("test", 0)];
    let evidence = base_evidence(&ndjson, allowed, changed, required, checks);
    let created_at = Timestamp::new("2026-12-30T10:06:00Z").unwrap();

    // 1. Failure delivery outcome must never prepare a success notification intent
    let (run, failure_delivery) =
        sample_run_and_delivery(DeliveryOutcome::Failure, "origin-thread-1");
    let host_ctx = HostContext::new(ORIGIN_SESSION, "origin-thread-1").unwrap();
    assert_eq!(
        prepare_success_notification_intent(
            &run,
            &failure_delivery,
            &host_ctx,
            created_at.clone(),
            &evidence,
        ),
        Err(ExecutionError::NonSuccessDeliveryOutcome)
    );

    // 2. Host origin mismatch against run record
    let (run, delivery) = sample_run_and_delivery(DeliveryOutcome::Success, "origin-thread-1");
    let wrong_host = HostContext::new(ORIGIN_SESSION, "origin-thread-2").unwrap();
    assert_eq!(
        prepare_success_notification_intent(
            &run,
            &delivery,
            &wrong_host,
            created_at.clone(),
            &evidence,
        ),
        Err(ExecutionError::HostOriginMismatch)
    );

    // 3. Invalid run version
    let mut bad_run = run.clone();
    bad_run.version = PROTOCOL_VERSION + 1;
    assert!(matches!(
        prepare_success_notification_intent(
            &bad_run,
            &delivery,
            &host_ctx,
            created_at.clone(),
            &evidence,
        ),
        Err(ExecutionError::InvalidProtocolRecord(_))
    ));

    // 4. Delivery record bound to a different task_id
    let mut mismatched_delivery = delivery.clone();
    mismatched_delivery.task_id = TaskId::new("other-task").unwrap();
    assert!(matches!(
        prepare_success_notification_intent(
            &run,
            &mismatched_delivery,
            &host_ctx,
            created_at.clone(),
            &evidence,
        ),
        Err(ExecutionError::InvalidProtocolRecord(_))
    ));

    // 5. Simulated origin thread in run/delivery cannot match any valid HostContext
    let (sim_run, sim_delivery) =
        sample_run_and_delivery(DeliveryOutcome::Success, SIMULATED_ORIGIN_THREAD_ID);
    assert_eq!(
        prepare_success_notification_intent(
            &sim_run,
            &sim_delivery,
            &host_ctx,
            created_at.clone(),
            &evidence,
        ),
        Err(ExecutionError::HostOriginMismatch)
    );

    // 6. Evidence task mismatch against run.task_id
    let mut wrong_task_evidence = evidence.clone();
    wrong_task_evidence.task = "different-task";
    assert_eq!(
        prepare_success_notification_intent(
            &run,
            &delivery,
            &host_ctx,
            created_at.clone(),
            &wrong_task_evidence,
        ),
        Err(ExecutionError::BindingMismatch { field: "task" })
    );

    // 7. Evidence fails assessment (e.g. host observed timeout)
    let mut timed_out_evidence = evidence.clone();
    timed_out_evidence.timed_out = true;
    assert_eq!(
        prepare_success_notification_intent(
            &run,
            &delivery,
            &host_ctx,
            created_at,
            &timed_out_evidence,
        ),
        Err(ExecutionError::ProcessTimedOut)
    );
}

#[test]
fn assess_enforces_required_request_review_permission_mode_and_nonblank_response() {
    let allowed = &["src/execution.rs"];
    let changed = &["src/execution.rs"];
    let required = &["test"];
    let checks = &[("test", 0)];
    let canary = "SENSITIVE_PROVIDER_CANARY_7731";

    // Missing, null, wrong-type, blank, or non-request-review permission_mode in init.
    let bad_inits = [
        serde_json::json!({
            "event": "init",
            "conversation_id": WORKER_SESSION,
            "init": {
                "model": TEST_MODEL,
                "cwd": TEST_CWD
            }
        }),
        serde_json::json!({
            "event": "init",
            "conversation_id": WORKER_SESSION,
            "init": {
                "model": TEST_MODEL,
                "cwd": TEST_CWD,
                "permission_mode": null
            }
        }),
        serde_json::json!({
            "event": "init",
            "conversation_id": WORKER_SESSION,
            "init": {
                "model": TEST_MODEL,
                "cwd": TEST_CWD,
                "permission_mode": true
            }
        }),
        serde_json::json!({
            "event": "init",
            "conversation_id": WORKER_SESSION,
            "init": {
                "model": TEST_MODEL,
                "cwd": TEST_CWD,
                "permission_mode": ""
            }
        }),
        serde_json::json!({
            "event": "init",
            "conversation_id": WORKER_SESSION,
            "init": {
                "model": TEST_MODEL,
                "cwd": TEST_CWD,
                "permission_mode": "strict"
            }
        }),
        serde_json::json!({
            "event": "init",
            "conversation_id": WORKER_SESSION,
            "init": {
                "model": TEST_MODEL,
                "cwd": TEST_CWD,
                "permission_mode": format!("auto-{canary}")
            }
        }),
        serde_json::json!({
            "event": "init",
            "conversation_id": WORKER_SESSION,
            "init": {
                "model": TEST_MODEL,
                "cwd": TEST_CWD,
                "permission_mode": "REQUEST-REVIEW"
            }
        }),
    ];
    for bad_init in bad_inits {
        let stream = format!(
            "{bad_init}\n{}\n",
            result_line(WORKER_SESSION, "SUCCESS", "ok")
        );
        let ev = base_evidence(&stream, allowed, changed, required, checks);
        let err = assess("task-m36-h3", "origin-thread-1", &ev).unwrap_err();
        assert_eq!(err, ExecutionError::InvalidInitPayload { line: 1 });
        assert!(!err.to_string().contains(canary));
    }

    // Missing, null, wrong-type, or blank result.response.
    let bad_results = [
        serde_json::json!({
            "event": "result",
            "result": {
                "conversation_id": WORKER_SESSION,
                "status": "SUCCESS"
            }
        }),
        serde_json::json!({
            "event": "result",
            "result": {
                "conversation_id": WORKER_SESSION,
                "status": "SUCCESS",
                "response": null
            }
        }),
        serde_json::json!({
            "event": "result",
            "result": {
                "conversation_id": WORKER_SESSION,
                "status": "SUCCESS",
                "response": ""
            }
        }),
        serde_json::json!({
            "event": "result",
            "result": {
                "conversation_id": WORKER_SESSION,
                "status": "SUCCESS",
                "response": "   \t\r\n  "
            }
        }),
        serde_json::json!({
            "event": "result",
            "result": {
                "conversation_id": WORKER_SESSION,
                "status": "SUCCESS",
                "response": 42
            }
        }),
    ];
    for bad_result in bad_results {
        let stream = format!(
            "{}\n{bad_result}\n",
            init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD)
        );
        let ev = base_evidence(&stream, allowed, changed, required, checks);
        let err = assess("task-m36-h3", "origin-thread-1", &ev).unwrap_err();
        assert_eq!(err, ExecutionError::InvalidResultPayload { line: 2 });
    }
}

#[test]
fn captured_turn_bridges_synthetic_stream_to_evidence_assess_and_notification_intent() {
    use pairtern::execution::CapturedTurn;

    const AGY_MODEL: &str = "gemini-4-neon-high";
    let (run, delivery) = sample_run_and_delivery(DeliveryOutcome::Success, "origin-thread-1");
    let host_ctx = HostContext::new(ORIGIN_SESSION, "origin-thread-1").unwrap();
    let created_at = Timestamp::new("2026-12-30T10:15:00Z").unwrap();

    let lines = [
        init_line(WORKER_SESSION, AGY_MODEL, TEST_CWD),
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": WORKER_SESSION,
                "step_index": 0,
                "state": "DONE",
                "step_type": "user_input",
                "text": "Apply worktree change"
            }
        })
        .to_string(),
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": WORKER_SESSION,
                "step_index": 1,
                "state": "DONE",
                "step_type": "checkpoint"
            }
        })
        .to_string(),
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": WORKER_SESSION,
                "step_index": 2,
                "state": "ACTIVE",
                "step_type": "tool",
                "tool_name": "edit_file",
                "tool_info": {"name": "edit_file", "call_id": "call-1"}
            }
        })
        .to_string(),
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": WORKER_SESSION,
                "step_index": 2,
                "state": "DONE",
                "step_type": "tool",
                "tool_name": "edit_file",
                "tool_info": {"name": "edit_file", "call_id": "call-1"}
            }
        })
        .to_string(),
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": WORKER_SESSION,
                "step_index": 3,
                "state": "DONE",
                "step_type": "agent_response",
                "text": "Updated file in worktree."
            }
        })
        .to_string(),
        result_line(WORKER_SESSION, "SUCCESS", "Worktree update complete."),
    ];
    let ndjson = format!("{}\n", lines.join("\n"));

    // Phase 1 -> Phase 2 bridge: bind exact stream and canonical init session.
    let captured = CapturedTurn::parse(AGY_MODEL, TEST_CWD, &ndjson)
        .expect("valid synthetic AGY stream should bind to CapturedTurn");
    assert_eq!(captured.session().as_str(), WORKER_SESSION);
    assert_eq!(captured.model(), AGY_MODEL);
    assert_eq!(captured.cwd(), TEST_CWD);
    assert_eq!(captured.ndjson(), ndjson);

    // Host supplies independent post-capture facts (never fabricated by PairTern).
    let allowed = &["src/live.rs", "src/execution.rs"];
    let changed = &["src/live.rs"];
    let required = &["fmt", "build", "test"];
    let checks = &[("fmt", 0), ("build", 0), ("test", 0)];

    let evidence = captured.evidence(
        run.task_id.as_str(),
        run.origin_thread_id.as_str(),
        allowed,
        changed,
        required,
        checks,
    );
    assert_eq!(evidence.session, WORKER_SESSION);
    assert_eq!(evidence.ndjson, ndjson);
    assert_eq!(
        assess(
            run.task_id.as_str(),
            run.origin_thread_id.as_str(),
            &evidence
        ),
        Ok(())
    );
    assert_eq!(
        captured.assess(
            run.task_id.as_str(),
            run.origin_thread_id.as_str(),
            allowed,
            changed,
            required,
            checks,
        ),
        Ok(())
    );

    let intent = captured
        .prepare_success_notification_intent(
            &run,
            &delivery,
            &host_ctx,
            created_at.clone(),
            allowed,
            changed,
            required,
            checks,
        )
        .expect("captured turn bridge must prepare validated NotificationIntentRecord");
    assert_eq!(intent.validate_against(&run, &delivery), Ok(()));
    let expected_event_id = compute_event_id(&run, &delivery, host_ctx.session_uuid());
    assert_eq!(intent.event_id, expected_event_id);
    assert_eq!(
        intent.message,
        build_safe_notification_message(
            &expected_event_id,
            &run.run_id,
            &run.task_id,
            &delivery.message_id,
        )
        .unwrap()
    );
}

#[test]
fn captured_turn_rejects_session_mode_response_and_lifecycle_anomalies() {
    use pairtern::execution::CapturedTurn;

    // Blank model or cwd
    let valid = minimal_valid_ndjson();
    assert_eq!(
        CapturedTurn::parse("  ", TEST_CWD, &valid),
        Err(ExecutionError::BlankField { field: "model" })
    );
    assert_eq!(
        CapturedTurn::parse(TEST_MODEL, "", &valid),
        Err(ExecutionError::BlankField { field: "cwd" })
    );

    // Nil UUID and uppercase UUID in init are rejected
    let nil_stream = format!(
        "{}\n{}\n",
        init_line("00000000-0000-0000-0000-000000000000", TEST_MODEL, TEST_CWD),
        result_line("00000000-0000-0000-0000-000000000000", "SUCCESS", "ok")
    );
    assert!(matches!(
        CapturedTurn::parse(TEST_MODEL, TEST_CWD, &nil_stream),
        Err(ExecutionError::InvalidSessionUuid(_))
    ));

    let upper_stream = format!(
        "{}\n{}\n",
        init_line("11111111-2222-3333-4444-55555555555A", TEST_MODEL, TEST_CWD),
        result_line("11111111-2222-3333-4444-55555555555A", "SUCCESS", "ok")
    );
    assert!(matches!(
        CapturedTurn::parse(TEST_MODEL, TEST_CWD, &upper_stream),
        Err(ExecutionError::InvalidSessionUuid(_))
    ));

    // Session mismatch between init and result
    let cross_session = format!(
        "{}\n{}\n",
        init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
        result_line(OTHER_SESSION, "SUCCESS", "ok")
    );
    assert_eq!(
        CapturedTurn::parse(TEST_MODEL, TEST_CWD, &cross_session),
        Err(ExecutionError::SessionMismatch { line: 2 })
    );

    // Model and cwd mismatch
    assert_eq!(
        CapturedTurn::parse("other-model", TEST_CWD, &valid),
        Err(ExecutionError::ModelMismatch { line: 1 })
    );
    assert_eq!(
        CapturedTurn::parse(TEST_MODEL, r"D:\other\worktree", &valid),
        Err(ExecutionError::CwdMismatch { line: 1 })
    );

    // Incomplete stream (missing result)
    let incomplete = format!("{}\n", init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD));
    assert_eq!(
        CapturedTurn::parse(TEST_MODEL, TEST_CWD, &incomplete),
        Err(ExecutionError::MissingResult)
    );

    // Timeout in result despite status == SUCCESS
    let timed_out = format!(
        "{}\n{}\n",
        init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
        serde_json::json!({
            "event": "result",
            "result": {
                "conversation_id": WORKER_SESSION,
                "status": "SUCCESS",
                "timed_out": true,
                "response": "partial"
            }
        })
    );
    assert_eq!(
        CapturedTurn::parse(TEST_MODEL, TEST_CWD, &timed_out),
        Err(ExecutionError::NonSuccessResultStatus { line: 2 })
    );

    // Blank response in result
    let blank_resp = format!(
        "{}\n{}\n",
        init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
        result_line(WORKER_SESSION, "SUCCESS", "   ")
    );
    assert_eq!(
        CapturedTurn::parse(TEST_MODEL, TEST_CWD, &blank_resp),
        Err(ExecutionError::InvalidResultPayload { line: 2 })
    );
}

#[test]
fn captured_turn_bridge_requires_real_host_facts_and_rejects_failure_delivery() {
    use pairtern::execution::CapturedTurn;

    let ndjson = minimal_valid_ndjson();
    let captured = CapturedTurn::parse(TEST_MODEL, TEST_CWD, &ndjson).unwrap();
    let (run, success_delivery) =
        sample_run_and_delivery(DeliveryOutcome::Success, "origin-thread-1");
    let (_, failure_delivery) =
        sample_run_and_delivery(DeliveryOutcome::Failure, "origin-thread-1");
    let host_ctx = HostContext::new(ORIGIN_SESSION, "origin-thread-1").unwrap();
    let wrong_host = HostContext::new(ORIGIN_SESSION, "origin-thread-2").unwrap();
    let created_at = Timestamp::new("2026-12-30T10:16:00Z").unwrap();

    // Missing changed paths or missing/failing checks are never fabricated
    assert_eq!(
        captured.assess(
            "task-m36-h3",
            "origin-thread-1",
            &["src/execution.rs"],
            &[],
            &["test"],
            &[("test", 0)],
        ),
        Err(ExecutionError::EmptyChangedPaths)
    );
    assert_eq!(
        captured.assess(
            "task-m36-h3",
            "origin-thread-1",
            &["src/execution.rs"],
            &["src/execution.rs"],
            &["fmt", "test"],
            &[("fmt", 0)],
        ),
        Err(ExecutionError::MissingRequiredCheck)
    );
    assert_eq!(
        captured.assess(
            "task-m36-h3",
            "origin-thread-1",
            &["src/execution.rs"],
            &["src/execution.rs"],
            &["test"],
            &[("test", 1)],
        ),
        Err(ExecutionError::FailedCheck { exit_code: 1 })
    );
    assert_eq!(
        captured.assess(
            "task-m36-h3",
            "origin-thread-1",
            &["src/execution.rs"],
            &["src/other.rs"],
            &["test"],
            &[("test", 0)],
        ),
        Err(ExecutionError::ChangedPathOutOfScope)
    );

    // Non-success delivery and wrong origin remain blocked
    assert_eq!(
        captured.prepare_success_notification_intent(
            &run,
            &failure_delivery,
            &host_ctx,
            created_at.clone(),
            &["src/execution.rs"],
            &["src/execution.rs"],
            &["test"],
            &[("test", 0)],
        ),
        Err(ExecutionError::NonSuccessDeliveryOutcome)
    );
    assert_eq!(
        captured.prepare_success_notification_intent(
            &run,
            &success_delivery,
            &wrong_host,
            created_at,
            &["src/execution.rs"],
            &["src/execution.rs"],
            &["test"],
            &[("test", 0)],
        ),
        Err(ExecutionError::HostOriginMismatch)
    );
}

#[cfg(windows)]
#[test]
fn capture_agy_rejects_invalid_inputs_and_unpinned_paths_without_spawning() {
    use pairtern::native::capture_agy;
    use std::fs;
    use std::io;
    use std::os::windows::fs::MetadataExt;
    use std::path::Path;

    let valid_pin = "0".repeat(128);
    let dummy_exe = Path::new(r"C:\nonexistent-pairtern-test\agy.exe");
    let dummy_cwd = Path::new(r"C:\nonexistent-pairtern-test\worktree");

    // Blank and oversized prompts rejected before touching filesystem
    assert_eq!(
        capture_agy(dummy_exe, &valid_pin, dummy_cwd, "   \n", 30),
        Err("invalid_prompt")
    );
    let oversized = "a".repeat(pairtern::development::MAX_PROMPT + 1);
    assert_eq!(
        capture_agy(dummy_exe, &valid_pin, dummy_cwd, &oversized, 30),
        Err("invalid_prompt")
    );

    // Timeout bounds 1..=2700 enforced
    assert_eq!(
        capture_agy(dummy_exe, &valid_pin, dummy_cwd, "ok", 0),
        Err("invalid_timeout")
    );
    assert_eq!(
        capture_agy(dummy_exe, &valid_pin, dummy_cwd, "ok", 2701),
        Err("invalid_timeout")
    );

    // Relative cwd rejected
    assert_eq!(
        capture_agy(dummy_exe, &valid_pin, Path::new("."), "ok", 30),
        Err("workspace_path")
    );

    // Temp fixture (non-executable bytes; never matches pin so never spawns)
    let id = pairtern::generate_unique_run_id().unwrap();
    let root = std::env::temp_dir().join(id.as_str());
    fs::create_dir(&root).unwrap();
    let fake_exe = root.join("agy.exe");
    let wrong_name = root.join("other.exe");
    fs::write(&fake_exe, b"non-executable fixture").unwrap();
    fs::write(&wrong_name, b"non-executable fixture").unwrap();

    // Check whether the current sandbox permits ancestor metadata checks on temp_dir
    let mut ancestors_trusted = true;
    for ancestor in root.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(meta) if meta.file_attributes() & 0x400 == 0 => {}
            Ok(_) => ancestors_trusted = false,
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => ancestors_trusted = false,
            Err(err) => panic!("unexpected metadata error: {err}"),
        }
    }

    if ancestors_trusted {
        // Uppercase or short SHA-512 pin rejected
        assert_eq!(
            capture_agy(&fake_exe, &"A".repeat(128), &root, "ok", 30),
            Err("invalid_pin")
        );
        assert_eq!(
            capture_agy(&fake_exe, "abcd", &root, "ok", 30),
            Err("invalid_pin")
        );

        // Relative exe, parent traversal, and non-agy.exe filename rejected
        assert_eq!(
            capture_agy(Path::new("agy.exe"), &valid_pin, &root, "ok", 30),
            Err("provider_path")
        );
        assert_eq!(
            capture_agy(&wrong_name, &valid_pin, &root, "ok", 30),
            Err("provider_path")
        );
        assert_eq!(
            capture_agy(
                &root.join("..").join("agy.exe"),
                &valid_pin,
                &root,
                "ok",
                30
            ),
            Err("provider_path")
        );

        // File passed as cwd rejected
        assert_eq!(
            capture_agy(&fake_exe, &valid_pin, &fake_exe, "ok", 30),
            Err("workspace_path")
        );

        // Valid paths with mismatched SHA-512 rejected before any spawn
        assert_eq!(
            capture_agy(&fake_exe, &valid_pin, &root, "ok", 30),
            Err("provider_changed")
        );
    }

    let _ = fs::remove_file(&fake_exe);
    let _ = fs::remove_file(&wrong_name);
    let _ = fs::remove_dir(&root);
}

#[test]
fn assess_allows_and_counts_benign_metadata_events_and_envelope_fields() {
    use pairtern::execution::CapturedTurn;

    let lines = [
        serde_json::json!({
            "event": "init",
            "conversation_id": WORKER_SESSION,
            "timestamp": "2026-12-30T10:00:00Z",
            "seq": 1,
            "trace_id": "trace-001",
            "init": {
                "model": TEST_MODEL,
                "cwd": TEST_CWD,
                "permission_mode": "request-review"
            }
        })
        .to_string(),
        serde_json::json!({
            "event": "metadata",
            "conversation_id": WORKER_SESSION,
            "timestamp": "2026-12-30T10:00:01Z",
            "metadata": {
                "client_version": "1.7.0",
                "latency_ms": 12
            }
        })
        .to_string(),
        serde_json::json!({
            "event": "heartbeat",
            "conversation_id": WORKER_SESSION,
            "seq": 2
        })
        .to_string(),
        serde_json::json!({
            "event": "usage",
            "conversation_id": WORKER_SESSION,
            "usage": {
                "input_tokens": 100,
                "output_tokens": 50
            }
        })
        .to_string(),
        serde_json::json!({
            "event": "result",
            "conversation_id": WORKER_SESSION,
            "client_version": "1.7.0",
            "result": {
                "conversation_id": WORKER_SESSION,
                "status": "SUCCESS",
                "response": "Completed cleanly."
            }
        })
        .to_string(),
    ];
    let ndjson = format!("{}\n", lines.join("\n"));

    let turn = CapturedTurn::parse(TEST_MODEL, TEST_CWD, &ndjson)
        .expect("benign metadata events and fields must be accepted");
    assert_eq!(turn.metadata().benign_metadata_events, 3);
    assert_eq!(turn.metadata().benign_metadata_fields, 4);
    assert_eq!(
        turn.assess(
            "task-m38b",
            "origin-thread-1",
            &["src/execution.rs"],
            &["src/execution.rs"],
            &["test"],
            &[("test", 0)],
        ),
        Ok(())
    );
}

#[test]
fn assess_rejects_ambiguous_controls_and_mismatched_session_in_metadata() {
    use pairtern::execution::CapturedTurn;

    // Ambiguous control events are rejected.
    for bad_event in [
        r#"{"event":"approval_request","conversation_id":"11111111-2222-3333-4444-555555555555"}"#,
        r#"{"event":"permission_prompt","conversation_id":"11111111-2222-3333-4444-555555555555"}"#,
        r#"{"event":"billing","conversation_id":"11111111-2222-3333-4444-555555555555"}"#,
        r#"{"event":"fallback","conversation_id":"11111111-2222-3333-4444-555555555555"}"#,
    ] {
        let stream = format!(
            "{}\n{bad_event}\n{}\n",
            init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
            result_line(WORKER_SESSION, "SUCCESS", "ok")
        );
        assert_eq!(
            CapturedTurn::parse(TEST_MODEL, TEST_CWD, &stream),
            Err(ExecutionError::UnknownEnvelope { line: 2 })
        );
    }

    // Benign metadata event carrying ambiguous control keys or structured errors is rejected.
    for bad_meta in [
        r#"{"event":"metadata","conversation_id":"11111111-2222-3333-4444-555555555555","metadata":{"approval":true}}"#,
        r#"{"event":"metadata","conversation_id":"11111111-2222-3333-4444-555555555555","metadata":{"bypass_sandbox":true}}"#,
        r#"{"event":"metadata","conversation_id":"11111111-2222-3333-4444-555555555555","metadata":{"useG1Credits":true}}"#,
        r#"{"event":"metadata","conversation_id":"11111111-2222-3333-4444-555555555555","control":"override"}"#,
    ] {
        let stream = format!(
            "{}\n{bad_meta}\n{}\n",
            init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
            result_line(WORKER_SESSION, "SUCCESS", "ok")
        );
        assert_eq!(
            CapturedTurn::parse(TEST_MODEL, TEST_CWD, &stream),
            Err(ExecutionError::UnknownEnvelopeField { line: 2 })
        );
    }

    // Benign metadata carrying structured error rejects as StreamErrorEvent.
    let err_meta = format!(
        "{}\n{{\"event\":\"metadata\",\"conversation_id\":\"{WORKER_SESSION}\",\"metadata\":{{\"error\":\"quota_exceeded\"}}}}\n{}\n",
        init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
        result_line(WORKER_SESSION, "SUCCESS", "ok")
    );
    assert_eq!(
        CapturedTurn::parse(TEST_MODEL, TEST_CWD, &err_meta),
        Err(ExecutionError::StreamErrorEvent { line: 2 })
    );

    // Metadata with wrong session UUID rejects as SessionMismatch.
    let wrong_session_meta = format!(
        "{}\n{{\"event\":\"heartbeat\",\"conversation_id\":\"{OTHER_SESSION}\"}}\n{}\n",
        init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
        result_line(WORKER_SESSION, "SUCCESS", "ok")
    );
    assert_eq!(
        CapturedTurn::parse(TEST_MODEL, TEST_CWD, &wrong_session_meta),
        Err(ExecutionError::SessionMismatch { line: 2 })
    );

    // Metadata before init is rejected with MissingInit.
    let pre_init_meta = format!(
        "{{\"event\":\"heartbeat\"}}\n{}\n{}\n",
        init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD),
        result_line(WORKER_SESSION, "SUCCESS", "ok")
    );
    assert_eq!(
        CapturedTurn::parse(TEST_MODEL, TEST_CWD, &pre_init_meta),
        Err(ExecutionError::MissingInit)
    );
}

#[test]
fn p0b_rejects_conflicting_control_and_payment_requests_while_allowing_benign_usage_and_text() {
    use pairtern::execution::CapturedTurn;

    let canary = "SENSITIVE_PAYMENT_CANARY_99182";
    let init = init_line(WORKER_SESSION, TEST_MODEL, TEST_CWD);

    // 1. Exact P0-B counterexample: both payment:{confirmation_required:true} and approval_request:true inside result.
    let counterexample = format!(
        "{init}\n{}\n",
        serde_json::json!({
            "event": "result",
            "conversation_id": WORKER_SESSION,
            "result": {
                "conversation_id": WORKER_SESSION,
                "status": "SUCCESS",
                "response": "fixture ok",
                "payment": { "confirmation_required": true, "note": canary },
                "approval_request": true
            }
        })
    );
    let err = CapturedTurn::parse(TEST_MODEL, TEST_CWD, &counterexample)
        .expect_err("P0-B counterexample inside result must be rejected before accepting success");
    assert_eq!(err, ExecutionError::ConflictingControlRequest { line: 2 });
    assert!(!err.to_string().contains(canary));
    assert!(!format!("{err:?}").contains(canary));

    // 2. Each control/payment field separately, aliases, nested objects/arrays (including metadata),
    //    and explicit erroneous controls inside result must all be rejected.
    let conflicting_results = [
        serde_json::json!({
            "conversation_id": WORKER_SESSION,
            "status": "SUCCESS",
            "response": "ok",
            "payment": { "confirmation_required": true }
        }),
        serde_json::json!({
            "conversation_id": WORKER_SESSION,
            "status": "SUCCESS",
            "response": "ok",
            "approval_request": true
        }),
        serde_json::json!({
            "conversation_id": WORKER_SESSION,
            "status": "SUCCESS",
            "response": "ok",
            "approvalRequest": true
        }),
        serde_json::json!({
            "conversation_id": WORKER_SESSION,
            "status": "SUCCESS",
            "response": "ok",
            "payment-required": true
        }),
        serde_json::json!({
            "conversation_id": WORKER_SESSION,
            "status": "SUCCESS",
            "response": "ok",
            "confirmationRequired": true
        }),
        serde_json::json!({
            "conversation_id": WORKER_SESSION,
            "status": "SUCCESS",
            "response": "ok",
            "useG1Credits": true
        }),
        serde_json::json!({
            "conversation_id": WORKER_SESSION,
            "status": "SUCCESS",
            "response": "ok",
            "billing": { "upgrade_required": true }
        }),
        serde_json::json!({
            "conversation_id": WORKER_SESSION,
            "status": "SUCCESS",
            "response": "ok",
            "metadata": { "payment": { "confirmation_required": true } }
        }),
        serde_json::json!({
            "conversation_id": WORKER_SESSION,
            "status": "SUCCESS",
            "response": "ok",
            "metadata": { "nested": { "approvalRequest": true } }
        }),
        serde_json::json!({
            "conversation_id": WORKER_SESSION,
            "status": "SUCCESS",
            "response": "ok",
            "details": [{ "confirmation_required": true }]
        }),
        serde_json::json!({
            "conversation_id": WORKER_SESSION,
            "status": "SUCCESS",
            "response": "ok",
            "retry": true
        }),
        serde_json::json!({
            "conversation_id": WORKER_SESSION,
            "status": "SUCCESS",
            "response": "ok",
            "paid_fallback": "other-model"
        }),
        serde_json::json!({
            "conversation_id": WORKER_SESSION,
            "status": "SUCCESS",
            "response": "ok",
            "account_switch": true
        }),
        serde_json::json!({
            "conversation_id": WORKER_SESSION,
            "status": "SUCCESS",
            "response": "ok",
            "overage": true
        }),
        // Explicit erroneous controls (false/null/empty control keys are still rejected).
        serde_json::json!({
            "conversation_id": WORKER_SESSION,
            "status": "SUCCESS",
            "response": "ok",
            "approval_request": false
        }),
        serde_json::json!({
            "conversation_id": WORKER_SESSION,
            "status": "SUCCESS",
            "response": "ok",
            "payment": null
        }),
        serde_json::json!({
            "conversation_id": WORKER_SESSION,
            "status": "SUCCESS",
            "response": "ok",
            "payment": { "confirmation_required": false }
        }),
        serde_json::json!({
            "conversation_id": WORKER_SESSION,
            "status": "SUCCESS",
            "response": "ok",
            "control": "noop"
        }),
    ];
    for bad_res in conflicting_results {
        let stream = format!(
            "{init}\n{}\n",
            serde_json::json!({
                "event": "result",
                "conversation_id": WORKER_SESSION,
                "result": bad_res
            })
        );
        assert_eq!(
            CapturedTurn::parse(TEST_MODEL, TEST_CWD, &stream),
            Err(ExecutionError::ConflictingControlRequest { line: 2 }),
            "must reject conflicting result payload: {bad_res}"
        );
    }

    // 3. Conflicting structured error/status nested inside result.metadata is rejected.
    for bad_meta_status in [
        "payment_required",
        "approval_required",
        "confirmation_required",
    ] {
        let stream = format!(
            "{init}\n{}\n",
            serde_json::json!({
                "event": "result",
                "conversation_id": WORKER_SESSION,
                "result": {
                    "conversation_id": WORKER_SESSION,
                    "status": "SUCCESS",
                    "response": "ok",
                    "metadata": { "status": bad_meta_status }
                }
            })
        );
        assert_eq!(
            CapturedTurn::parse(TEST_MODEL, TEST_CWD, &stream),
            Err(ExecutionError::NonSuccessResultStatus { line: 2 })
        );
    }

    // 4. Conflicting controls inside init and step_update are also rejected.
    let bad_init = format!(
        "{}\n{}\n",
        serde_json::json!({
            "event": "init",
            "conversation_id": WORKER_SESSION,
            "init": {
                "model": TEST_MODEL,
                "cwd": TEST_CWD,
                "permission_mode": "request-review",
                "payment": { "confirmation_required": true }
            }
        }),
        result_line(WORKER_SESSION, "SUCCESS", "ok")
    );
    assert_eq!(
        CapturedTurn::parse(TEST_MODEL, TEST_CWD, &bad_init),
        Err(ExecutionError::ConflictingControlRequest { line: 1 })
    );

    let bad_step = format!(
        "{init}\n{}\n{}\n",
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": WORKER_SESSION,
                "step_index": 1,
                "state": "DONE",
                "step_type": "agent_response",
                "approval_request": true
            }
        }),
        result_line(WORKER_SESSION, "SUCCESS", "ok")
    );
    assert_eq!(
        CapturedTurn::parse(TEST_MODEL, TEST_CWD, &bad_step),
        Err(ExecutionError::ConflictingControlRequest { line: 2 })
    );

    // 5. Benign metadata-only stream (no terminal result) never yields positive status.
    let metadata_only = format!(
        "{init}\n{}\n",
        serde_json::json!({
            "event": "metadata",
            "conversation_id": WORKER_SESSION,
            "metadata": { "latency_ms": 10 }
        })
    );
    assert_eq!(
        CapturedTurn::parse(TEST_MODEL, TEST_CWD, &metadata_only),
        Err(ExecutionError::MissingResult)
    );

    // 6. Normal token usage, benign metadata, and harmless response/output prose mentioning
    //    billing, payment, approval, or 0 errors remain valid (never parsed as controls).
    let valid_stream = [
        init,
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": WORKER_SESSION,
                "step_index": 1,
                "state": "ACTIVE",
                "step_type": "tool",
                "tool_name": "run_command",
                "tool_info": {
                    "name": "run_command",
                    "parameters": { "CommandLine": "cargo test" }
                }
            }
        })
        .to_string(),
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": WORKER_SESSION,
                "step_index": 1,
                "state": "DONE",
                "step_type": "tool",
                "tool_name": "run_command",
                "tool_info": {
                    "name": "run_command",
                    "output": "billing docs check: 0 errors, approval_request mention in comment"
                }
            }
        })
        .to_string(),
        serde_json::json!({
            "event": "metadata",
            "conversation_id": WORKER_SESSION,
            "metadata": { "client_version": "1.7.0", "latency_ms": 15 }
        })
        .to_string(),
        serde_json::json!({
            "event": "result",
            "conversation_id": WORKER_SESSION,
            "client_version": "1.7.0",
            "result": {
                "conversation_id": WORKER_SESSION,
                "status": "SUCCESS",
                "response": "Updated billing documentation and payment comment; confirmation_required is only prose. 0 errors.",
                "finished_reason": "stop",
                "usage": {
                    "total_tokens": 250,
                    "input_tokens": 180,
                    "output_tokens": 70,
                    "cached_tokens": 20
                },
                "metadata": {
                    "latency_ms": 42,
                    "client_version": "1.7.0"
                }
            }
        })
        .to_string(),
    ]
    .join("\n");
    let turn = CapturedTurn::parse(TEST_MODEL, TEST_CWD, &valid_stream)
        .expect("normal usage, benign metadata, and harmless billing prose must remain valid");
    assert_eq!(turn.metadata().benign_metadata_events, 1);
    assert_eq!(turn.metadata().benign_metadata_fields, 1);
}
