#![cfg(windows)]
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use pairtern::development::{FAILURE_DETAILS_SCHEMA, FailureDetails, Proposal, Submission};
use pairtern::execution::StreamMetadataCounts;
use pairtern::git_worktree::{
    GIT_REV_PARSE_ARGS, GIT_STATUS_PORCELAIN_ARGS, GIT_WORKTREE_LIST_ARGS, GitCommandOutput,
    GitCommandRunner, build_readonly_git_args, build_readonly_git_env, parse_porcelain_v1_z,
    verify_git_linked_identity, verify_git_snapshot_equivalence,
};
use pairtern::native::worktree::{
    CHECK_GIT_LINKED_EQUIVALENT, ParsedWorktreeSummary, WORKTREE_SUMMARY_SCHEMA_V1,
    WORKTREE_SUMMARY_SCHEMA_V2, WorktreeDeliverySummary, build_worker_prompt,
    execute_worktree_with_git_deps, parse_worktree_request, parse_worktree_summary,
    verify_clean_linked_worktree_with_git,
};
use pairtern::native::{
    ContextMode, DEFAULT_VERIFIED_AGY_VERSION, MODEL, check_context_for_mode,
    inspect_profile_candidates, preflight_cli_args, proposal_invocation_args,
    proposal_settings_json, validate_profile_json, worktree_invocation_args,
    worktree_settings_json,
};
use pairtern::observation::{NATIVE_OBSERVATION_SCHEMA, extract_native_observation};
use pairtern::trusted::{OriginBinding, TransportObservation};
use pairtern::{
    ArtifactPayload, DeliveryArtifact, DeliveryOutcome, Digest, MessageId, PROTOCOL_VERSION, RunId,
    RunRecord, RunState, STORE_DIR_NAME, TaskId, ThreadId, Timestamp, UntrustedDeliveryEvidence,
    claim_handoff, compute_sha256_digest, development, generate_unique_run_id,
    load_review_evidence,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256, Sha512};

const ORIGIN_UUID: &str = "11111111-2222-4333-8444-555555555555";
const AGY_SESSION_UUID: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
const SAMPLE_HEAD_OID: &str = "0123456789abcdef0123456789abcdef01234567";

static SEQ: AtomicU64 = AtomicU64::new(1);

struct ScopedDir {
    root: PathBuf,
}

impl ScopedDir {
    fn new(label: &str) -> Self {
        let pid = std::process::id();
        let base = std::env::temp_dir();
        for _ in 0..256 {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("pairtern-m38b-{label}-{pid}-{n}"));
            if fs::create_dir(&dir).is_ok() {
                return Self { root: dir };
            }
        }
        panic!("failed to allocate unique temp dir");
    }

    fn path(&self) -> &Path {
        &self.root
    }
}

impl Drop for ScopedDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct OfflineLinkedGitFixture {
    _root: ScopedDir,
    store_base: PathBuf,
    main_wt: PathBuf,
    common_dir: PathBuf,
    git_dir: PathBuf,
    worktree: PathBuf,
}

impl OfflineLinkedGitFixture {
    fn new(label: &str) -> Self {
        let root = ScopedDir::new(label);
        let store_base = root.path().join("store-base");
        let main_wt = root.path().join("main-repo");
        let common_dir = main_wt.join(".git");
        let git_dir = common_dir.join("worktrees").join("wt1");
        let worktree = root.path().join("linked-wt");

        fs::create_dir_all(&store_base).unwrap();
        fs::create_dir_all(common_dir.join("info")).unwrap();
        fs::create_dir_all(&git_dir).unwrap();
        fs::create_dir_all(worktree.join("src")).unwrap();

        let git_dir_fwd = git_dir.to_str().unwrap().replace('\\', "/");
        fs::write(worktree.join(".git"), format!("gitdir: {git_dir_fwd}\n")).unwrap();
        let wt_git_fwd = worktree.join(".git").to_str().unwrap().replace('\\', "/");
        fs::write(git_dir.join("gitdir"), format!("{wt_git_fwd}\n")).unwrap();
        fs::write(git_dir.join("commondir"), "../..\n").unwrap();
        fs::write(git_dir.join("HEAD"), format!("{SAMPLE_HEAD_OID}\n")).unwrap();
        fs::write(common_dir.join("info").join("exclude"), "# local exclude\n").unwrap();
        fs::write(
            worktree.join("src").join("lib.rs"),
            "pub fn version() -> u32 { 1 }\n",
        )
        .unwrap();

        Self {
            _root: root,
            store_base,
            main_wt,
            common_dir,
            git_dir,
            worktree,
        }
    }

    fn rev_parse_stdout(&self, head: &str) -> Vec<u8> {
        format!(
            "{}\n{}\n{}\ntrue\nfalse\n{}\n",
            self.worktree.display(),
            self.git_dir.display(),
            self.common_dir.display(),
            head
        )
        .into_bytes()
    }

    fn worktree_list_stdout(&self, head: &str) -> Vec<u8> {
        format!(
            "worktree {}\nHEAD {head}\nbranch refs/heads/main\n\nworktree {}\nHEAD {head}\nbranch refs/heads/wt1\n",
            self.main_wt.display(),
            self.worktree.display()
        )
        .into_bytes()
    }
}

struct MockGitRunner {
    rev_parse: Arc<Mutex<Vec<u8>>>,
    worktree_list: Arc<Mutex<Vec<u8>>>,
    status_porcelain: Arc<Mutex<Vec<u8>>>,
    calls: Arc<Mutex<Vec<Vec<String>>>>,
}

impl MockGitRunner {
    fn new(rev_parse: Vec<u8>, worktree_list: Vec<u8>, status_porcelain: Vec<u8>) -> Self {
        Self {
            rev_parse: Arc::new(Mutex::new(rev_parse)),
            worktree_list: Arc::new(Mutex::new(worktree_list)),
            status_porcelain: Arc::new(Mutex::new(status_porcelain)),
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn set_status(&self, bytes: Vec<u8>) {
        *self.status_porcelain.lock().unwrap() = bytes;
    }

    fn recorded_calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().clone()
    }
}

impl GitCommandRunner for MockGitRunner {
    fn run_readonly(
        &self,
        _worktree: &Path,
        subcommand_args: &[&str],
    ) -> Result<GitCommandOutput, &'static str> {
        self.calls
            .lock()
            .unwrap()
            .push(subcommand_args.iter().map(|s| (*s).to_string()).collect());
        if subcommand_args == GIT_REV_PARSE_ARGS {
            Ok(GitCommandOutput {
                exit_code: 0,
                stdout: self.rev_parse.lock().unwrap().clone(),
                stderr_len: 0,
            })
        } else if subcommand_args == GIT_WORKTREE_LIST_ARGS {
            Ok(GitCommandOutput {
                exit_code: 0,
                stdout: self.worktree_list.lock().unwrap().clone(),
                stderr_len: 0,
            })
        } else if subcommand_args == GIT_STATUS_PORCELAIN_ARGS {
            Ok(GitCommandOutput {
                exit_code: 0,
                stdout: self.status_porcelain.lock().unwrap().clone(),
                stderr_len: 0,
            })
        } else {
            Err("unexpected_git_subcommand")
        }
    }
}

#[test]
fn b1_fixed_invocations_and_settings_never_query_accounts_or_allow_spending_or_auto_confirm() {
    let preflight = preflight_cli_args();
    assert_eq!(preflight, ["--version"]);

    let prop_settings = proposal_settings_json();
    let wt_settings = worktree_settings_json();
    let prop_args = proposal_invocation_args(&prop_settings);
    let wt_args = worktree_invocation_args(&wt_settings);

    let forbidden_flags = [
        "login",
        "auth",
        "account",
        "whoami",
        "usage",
        "quota",
        "models",
        "billing",
        "credits",
        "purchase",
        "upgrade",
        "--auto-confirm",
        "--yolo",
        "--yes",
        "--allow-all",
        "--fallback",
    ];
    for list in [
        preflight.as_slice(),
        prop_args.as_slice(),
        wt_args.as_slice(),
    ] {
        for arg in list {
            let lower = arg.to_ascii_lowercase();
            // Skip the JSON payload of --settings (checked structurally below).
            if lower.starts_with('{') {
                continue;
            }
            for bad in forbidden_flags {
                assert!(
                    !lower.contains(bad),
                    "fixed invocation argument '{arg}' must not contain '{bad}'"
                );
            }
        }
    }

    assert!(prop_args.contains(&"--sandbox"));
    assert!(prop_args.contains(&"--no-server"));
    assert!(prop_args.contains(&"--disable-slash-commands"));
    assert!(prop_args.contains(&MODEL));
    assert!(wt_args.contains(&"--sandbox"));
    assert!(wt_args.contains(&"--no-server"));
    assert!(wt_args.contains(&"--disable-slash-commands"));
    assert!(wt_args.contains(&MODEL));

    for raw in [&prop_settings, &wt_settings] {
        let v: Value = serde_json::from_str(raw).unwrap();
        assert_eq!(v["useG1Credits"], false);
        assert_eq!(v["modelProvider"], "");
        assert_eq!(v["allowNonWorkspaceAccess"], false);
        assert_eq!(v["enableTerminalSandbox"], true);
        assert_eq!(v["disableSlashCommands"], true);
        assert!(v["permissions"].get("allow").is_none());
    }
    let wt_v: Value = serde_json::from_str(&wt_settings).unwrap();
    assert!(wt_v.get("toolPermission").is_none());
    let prop_v: Value = serde_json::from_str(&prop_settings).unwrap();
    assert_eq!(prop_v["toolPermission"], "strict");

    let req = pairtern::native::worktree::WorktreeRequest {
        worktree: r"D:\wt\linked".to_string(),
        prompt: "Add a helper".to_string(),
        allowed: vec!["src/lib.rs".to_string()],
        timeout_secs: 90,
        task_code: None,
        task_title: None,
    };
    let worker_prompt = build_worker_prompt(r"D:\wt\linked", &req).unwrap();
    assert!(worker_prompt.contains("never query or modify accounts"));
    assert!(worker_prompt.contains("new spending"));
    assert!(worker_prompt.contains("stop without retrying"));
}

#[test]
fn b1_profile_schema_preserves_legacy_key_rejects_duplicates_and_supports_confirmed_version() {
    let sha512 = "a".repeat(128);
    let sha256 = "b".repeat(64);
    let git_sha256 = "c".repeat(64);

    // Existing profile without agy_version defaults to old verified version 1.6.5.
    let existing = json!({
        "agy": r"C:\Tools\agy.exe",
        "agy_sha512": sha512,
        "codex": r"C:\Tools\codex.exe",
        "codex_sha256": sha256
    })
    .to_string();
    assert_eq!(
        validate_profile_json(existing.as_bytes()),
        Ok(DEFAULT_VERIFIED_AGY_VERSION.to_string())
    );

    // Legacy account_sha256 ignored without error.
    let with_legacy = json!({
        "agy": r"C:\Tools\agy.exe",
        "agy_sha512": sha512,
        "account_sha256": "legacy-ignored",
        "codex": r"C:\Tools\codex.exe",
        "codex_sha256": sha256
    })
    .to_string();
    assert_eq!(
        validate_profile_json(with_legacy.as_bytes()),
        Ok(DEFAULT_VERIFIED_AGY_VERSION.to_string())
    );

    // Explicit user-confirmed agy_version + optional paired git pin.
    let upgraded = json!({
        "agy": r"C:\Tools\agy.exe",
        "agy_sha512": sha512,
        "agy_version": "1.8.0-rc1",
        "codex": r"C:\Tools\codex.exe",
        "codex_sha256": sha256,
        "git": r"C:\Program Files\Git\cmd\git.exe",
        "git_sha256": git_sha256
    })
    .to_string();
    assert_eq!(
        validate_profile_json(upgraded.as_bytes()),
        Ok("1.8.0-rc1".to_string())
    );

    // Reject positional arrays, duplicate keys, unknown fields, bad version, unpaired git pin.
    let bad_profiles = [
        r#"["a","b","c","d"]"#.to_string(),
        format!(
            r#"{{"agy":"a","agy":"b","agy_sha512":"{sha512}","codex":"c","codex_sha256":"{sha256}"}}"#
        ),
        format!(
            r#"{{"agy":"a","agy_sha512":"{sha512}","codex":"c","codex_sha256":"{sha256}","useG1Credits":true}}"#
        ),
        format!(
            r#"{{"agy":"a","agy_sha512":"{sha512}","agy_version":"1.8.0 --extra","codex":"c","codex_sha256":"{sha256}"}}"#
        ),
        format!(
            r#"{{"agy":"a","agy_sha512":"{sha512}","codex":"c","codex_sha256":"{sha256}","git":"C:\\Git\\git.exe"}}"#
        ),
        format!(
            r#"{{"agy":"a","agy_sha512":"{sha512}","codex":"c","codex_sha256":"{sha256}","git":"C:\\Git\\git.exe","git_sha256":"NOTHEX"}}"#
        ),
    ];
    for bad in bad_profiles {
        assert_eq!(
            validate_profile_json(bad.as_bytes()),
            Err("profile_invalid"),
            "must reject {bad}"
        );
    }
}

#[test]
fn b1_observation_facts_stale_evidence_and_historical_v1_v2_summary_compatibility() {
    let stream = [
        json!({
            "event": "init",
            "conversation_id": AGY_SESSION_UUID,
            "init": {
                "model": MODEL,
                "permission_mode": "request-review",
                "cwd": r"D:\wt"
            }
        })
        .to_string(),
        json!({
            "event": "step_update",
            "conversation_id": AGY_SESSION_UUID,
            "step_update": {
                "conversation_id": AGY_SESSION_UUID,
                "step_index": 1,
                "step_type": "tool",
                "state": "ACTIVE",
                "tool_name": "run_command",
                "call_id": "cmd-1",
                "tool_info": {
                    "name": "run_command",
                    "parameters": {
                        "CommandLine": "cargo test --frozen --token sk-secret999",
                        "BypassSandbox": true
                    }
                }
            }
        })
        .to_string(),
        json!({
            "event": "step_update",
            "conversation_id": AGY_SESSION_UUID,
            "step_update": {
                "conversation_id": AGY_SESSION_UUID,
                "step_index": 1,
                "step_type": "tool",
                "state": "DONE",
                "tool_name": "run_command",
                "call_id": "cmd-1",
                "tool_info": {
                    "name": "run_command",
                    "output": "Command exited with code 0.\n\nCommand output:\nRAW_TEST_STDOUT_LINE\n"
                }
            }
        })
        .to_string(),
        json!({
            "event": "step_update",
            "conversation_id": AGY_SESSION_UUID,
            "step_update": {
                "conversation_id": AGY_SESSION_UUID,
                "step_index": 2,
                "step_type": "tool",
                "state": "ACTIVE",
                "tool_name": "edit_file",
                "call_id": "edit-2"
            }
        })
        .to_string(),
        json!({
            "event": "step_update",
            "conversation_id": AGY_SESSION_UUID,
            "step_update": {
                "conversation_id": AGY_SESSION_UUID,
                "step_index": 2,
                "step_type": "tool",
                "state": "DONE",
                "tool_name": "edit_file",
                "call_id": "edit-2"
            }
        })
        .to_string(),
        json!({
            "event": "result",
            "conversation_id": AGY_SESSION_UUID,
            "result": {
                "conversation_id": AGY_SESSION_UUID,
                "status": "SUCCESS",
                "response": "All tests passed! Edited file again afterwards."
            }
        })
        .to_string(),
    ]
    .join("\n");

    let obs = extract_native_observation(
        &stream,
        StreamMetadataCounts {
            benign_metadata_events: 1,
            benign_metadata_fields: 2,
        },
        128,
    );
    assert_eq!(obs.schema, NATIVE_OBSERVATION_SCHEMA);
    assert!(obs.untrusted_native_observation);
    assert!(!obs.independent_proof);
    assert!(!obs.claims_final_verification);
    assert!(obs.sandbox_bypass_requested);
    assert!(obs.file_mutation_after_last_command);
    assert!(obs.command_facts[0].ran_before_last_file_mutation);
    assert_eq!(obs.command_facts[0].exit_code, Some(0));
    let obs_json = serde_json::to_string(&obs).unwrap();
    assert!(!obs_json.contains("sk-secret999"));
    assert!(!obs_json.contains("RAW_TEST_STDOUT_LINE"));

    // Historical v1 summary stays readable.
    let v1_json = json!({
        "schema": WORKTREE_SUMMARY_SCHEMA_V1,
        "worktree": r"D:\wt",
        "session": AGY_SESSION_UUID,
        "model": MODEL,
        "baseline_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
        "after_digest": "sha256:1111111111111111111111111111111111111111111111111111111111111111",
        "allowed": ["src/lib.rs"],
        "changes": [],
        "checks": [],
        "note": "legacy",
        "engineering_verification": { "state": "blocked" }
    })
    .to_string();
    assert!(matches!(
        parse_worktree_summary(&v1_json),
        Ok(ParsedWorktreeSummary::V1(_))
    ));
}

#[test]
fn b2_readonly_git_identity_clean_check_and_equivalence_with_offline_fixtures() {
    let fx = OfflineLinkedGitFixture::new("git-identity");
    let runner = MockGitRunner::new(
        fx.rev_parse_stdout(SAMPLE_HEAD_OID),
        fx.worktree_list_stdout(SAMPLE_HEAD_OID),
        Vec::new(),
    );

    // Clean real linked worktree passes identity + clean baseline verification.
    let verified = verify_clean_linked_worktree_with_git(&fx.store_base, &fx.worktree, &runner)
        .expect("clean linked worktree should verify");
    let git_id = verified.git_identity.expect("git identity populated");
    assert_eq!(git_id.head_oid, SAMPLE_HEAD_OID);

    // Verify only read-only subcommands were invoked.
    let calls = runner.recorded_calls();
    assert!(calls.iter().any(|c| c[0] == "rev-parse"));
    assert!(calls.iter().any(|c| c[0] == "worktree" && c[1] == "list"));
    assert!(
        calls
            .iter()
            .any(|c| c[0] == "status" && c.contains(&"-z".to_string()))
    );

    // Dirty baseline is rejected before launch.
    runner.set_status(b" M src/lib.rs\0".to_vec());
    assert_eq!(
        verify_clean_linked_worktree_with_git(&fx.store_base, &fx.worktree, &runner).unwrap_err(),
        "worktree_dirty"
    );

    // Main worktree (git_dir == common_dir) is rejected.
    let main_runner = MockGitRunner::new(
        format!(
            "{}\n{}\n{}\ntrue\nfalse\n{}\n",
            fx.worktree.display(),
            fx.common_dir.display(),
            fx.common_dir.display(),
            SAMPLE_HEAD_OID
        )
        .into_bytes(),
        fx.worktree_list_stdout(SAMPLE_HEAD_OID),
        Vec::new(),
    );
    assert_eq!(
        verify_git_linked_identity(&main_runner, &fx.worktree, &fx.store_base).unwrap_err(),
        "worktree_not_linked"
    );

    // Verify fixed read-only flags & isolated env block fsmonitor, locks, and user config.
    let args = build_readonly_git_args(fx.worktree.to_str().unwrap(), GIT_STATUS_PORCELAIN_ARGS);
    assert!(args.contains(&"--no-optional-locks"));
    assert!(args.contains(&"core.fsmonitor=false"));
    let env_map: BTreeMap<&str, String> = build_readonly_git_env(r"C:\Windows")
        .into_iter()
        .map(|(k, v)| (k, v.into_string().unwrap()))
        .collect();
    assert_eq!(env_map["GIT_CONFIG_NOSYSTEM"], "1");
    assert_eq!(env_map["GIT_CONFIG_GLOBAL"], "NUL");

    // Equivalence checks: rename rejected as deletion, hidden file via .gitignore rejected.
    let baseline = BTreeMap::from([("src/lib.rs".to_string(), "sha256:111".to_string())]);
    let mut after_rename = BTreeMap::new();
    after_rename.insert("src/new.rs".to_string(), "sha256:111".to_string());
    let rename_status = parse_porcelain_v1_z(b"R  src/new.rs\0src/lib.rs\0").unwrap();
    let allowed = BTreeSet::from(["src/lib.rs", "src/new.rs"]);
    let err = verify_git_snapshot_equivalence(&baseline, &after_rename, &rename_status, &allowed)
        .unwrap_err();
    assert_eq!(err.code, "deletions_not_allowed");
    assert_eq!(err.detail_code, "file_renamed_or_deleted");
    assert!(err.offending_paths.contains(&"src/lib.rs".to_string()));
}

#[test]
fn b2_failure_details_validate_strictly_and_preserve_historical_submission_records() {
    let prompt = "update src/lib.rs";
    let input_digest = compute_sha256_digest(prompt.as_bytes());
    let make_artifact = |outcome, submission| DeliveryArtifact {
        version: PROTOCOL_VERSION,
        run_id: RunId::new("run-m38b-1").unwrap(),
        task_id: TaskId::new(development::TASK).unwrap(),
        origin_thread_id: ThreadId::new(ORIGIN_UUID).unwrap(),
        message_id: MessageId::new("msg-final-1").unwrap(),
        input_digest: input_digest.clone(),
        outcome,
        scenario_label: "development".to_string(),
        produced_at: Timestamp::new("2026-12-30T10:00:00Z").unwrap(),
        payload: ArtifactPayload::Development(submission),
    };

    // Historical failure JSON without failure_details remains valid.
    let legacy_sub: Submission = serde_json::from_str(
        r#"{"prompt":"update src/lib.rs","proposal":null,"failure":"out_of_scope_change"}"#,
    )
    .unwrap();
    assert!(legacy_sub.failure_details.is_none());
    assert!(
        make_artifact(DeliveryOutcome::Failure, legacy_sub)
            .validate_structure()
            .is_ok()
    );

    // Valid bounded failure_details passes validation.
    let valid_details = FailureDetails {
        schema: FAILURE_DETAILS_SCHEMA.to_string(),
        stage: "git_verification".to_string(),
        validated_session: Some(AGY_SESSION_UUID.to_string()),
        offending_paths: vec!["src/unapproved.rs".to_string()],
        offending_paths_truncated: false,
        baseline_digest: Some(
            "sha256:0000000000000000000000000000000000000000000000000000000000000000".to_string(),
        ),
        observed_digest: Some(
            "sha256:1111111111111111111111111111111111111111111111111111111111111111".to_string(),
        ),
        incomplete: true,
        detail_code: Some("ignore_rules_hid_files".to_string()),
    };
    let good_fail = Submission {
        prompt: prompt.to_string(),
        proposal: None,
        failure: Some("worktree_git_mismatch".to_string()),
        failure_details: Some(valid_details.clone()),
    };
    assert!(
        make_artifact(DeliveryOutcome::Failure, good_fail)
            .validate_structure()
            .is_ok()
    );

    // Failure details forbidden on Success delivery.
    let bad_success = Submission {
        prompt: prompt.to_string(),
        proposal: Some(Proposal {
            text: "ok".to_string(),
            model: MODEL.to_string(),
            total_tokens: None,
        }),
        failure: None,
        failure_details: Some(valid_details.clone()),
    };
    assert!(
        make_artifact(DeliveryOutcome::Success, bad_success)
            .validate_structure()
            .is_err()
    );

    // Unsafe absolute/traversal offending path or non-canonical session rejected.
    let mut bad_path = valid_details.clone();
    bad_path.offending_paths = vec![r"C:\secret\file.rs".to_string()];
    assert!(bad_path.validate().is_err());

    let mut bad_session = valid_details;
    bad_session.validated_session = Some("not-a-uuid".to_string());
    assert!(bad_session.validate().is_err());

    // Suppress unused imports in case test filters vary.
    let _ = (
        Digest::new("sha256:0000000000000000000000000000000000000000000000000000000000000000"),
        RunRecord::validate,
    );
}

#[test]
fn b3_doctor_print_profile_inspects_candidates_without_executing_unknown_programs_or_saving() {
    let fx = ScopedDir::new("print-profile");
    let bin_dir = fx.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();

    // Non-executable raw text bytes: attempting to spawn these would fail, proving zero execution.
    let agy_bytes = b"UNTRUSTED_UNKNOWN_AGY_BINARY_FIXTURE";
    let codex_bytes = b"UNTRUSTED_UNKNOWN_CODEX_BINARY_FIXTURE";
    let git_bytes = b"UNTRUSTED_UNKNOWN_GIT_BINARY_FIXTURE";
    let agy_path = bin_dir.join("agy.exe");
    let codex_path = bin_dir.join("codex.exe");
    let git_path = bin_dir.join("git.exe");
    fs::write(&agy_path, agy_bytes).unwrap();
    fs::write(&codex_path, codex_bytes).unwrap();
    fs::write(&git_path, git_bytes).unwrap();

    let expected_agy_sha512 = format!("{:x}", Sha512::digest(agy_bytes));
    let expected_codex_sha256 = format!("{:x}", Sha256::digest(codex_bytes));
    let expected_git_sha256 = format!("{:x}", Sha256::digest(git_bytes));

    // Without existing profile: hashes computed read-only, version unconfirmed, no auto-trust/save.
    let out = inspect_profile_candidates(std::slice::from_ref(&bin_dir), None);
    assert_eq!(out["ok"], true);
    assert_eq!(out["action"], "doctor");
    assert_eq!(out["mode"], "print_profile");
    assert_eq!(out["saved"], false);
    assert_eq!(out["trusted"], false);
    assert_eq!(out["executed_unknown_programs"], false);
    assert!(out["profile_template"].get("account_sha256").is_none());
    assert_eq!(out["candidates"]["agy"][0]["sha512"], expected_agy_sha512);
    assert!(out["candidates"]["agy"][0]["version"].is_null());
    assert_eq!(out["candidates"]["agy"][0]["matches_existing_pin"], false);
    assert_eq!(
        out["candidates"]["codex"][0]["sha256"],
        expected_codex_sha256
    );
    assert_eq!(out["candidates"]["git"][0]["sha256"], expected_git_sha256);

    // With matching existing profile: surfaces already user-confirmed version without executing.
    let existing_profile = json!({
        "agy": agy_path.to_str().unwrap(),
        "agy_sha512": expected_agy_sha512,
        "agy_version": "1.7.5",
        "codex": codex_path.to_str().unwrap(),
        "codex_sha256": expected_codex_sha256
    })
    .to_string();
    let out_pinned = inspect_profile_candidates(
        std::slice::from_ref(&bin_dir),
        Some(existing_profile.as_bytes()),
    );
    assert_eq!(
        out_pinned["candidates"]["agy"][0]["matches_existing_pin"],
        true
    );
    assert_eq!(out_pinned["candidates"]["agy"][0]["version"], "1.7.5");
    assert_eq!(out_pinned["profile_template"]["agy_version"], "1.7.5");
    assert!(
        out_pinned["profile_template"]
            .get("account_sha256")
            .is_none()
    );

    // Invoke CLI `pairtern handoff doctor --print-profile` with isolated fake env (no host scan, no writes!).
    let fake_home = fx.path().join("fake-home");
    fs::create_dir(&fake_home).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_pairtern"))
        .current_dir(fx.path())
        .args(["handoff", "doctor", "--print-profile"])
        .env("USERPROFILE", &fake_home)
        .env("LOCALAPPDATA", &fake_home)
        .env("ProgramFiles", &fake_home)
        .env("ProgramFiles(x86)", &fake_home)
        .env("PATH", &bin_dir)
        .env_remove("CODEX_THREAD_ID")
        .env_remove("CODEX_APP_RUNTIME_CLI_PATH")
        .stdin(Stdio::null())
        .output()
        .expect("run pairtern doctor --print-profile");
    assert_eq!(output.status.code(), Some(0));
    let val: Value =
        serde_json::from_slice(&output.stdout).expect("single JSON object from --print-profile");
    assert_eq!(val["ok"], true);
    assert_eq!(val["saved"], false);
    assert_eq!(val["trusted"], false);
    assert_eq!(val["executed_unknown_programs"], false);
    assert!(val["profile_template"].get("account_sha256").is_none());
    assert!(
        !fake_home.join(".pairtern-live").exists(),
        "doctor --print-profile must never write live.json"
    );
}

#[test]
fn b3_worktree_context_allows_trusted_project_instructions_and_distinguishes_risks() {
    // Allocate under root `target/` so `%USERPROFILE%` (which contains real `.gemini`/`.agents`)
    // is not an unrelated ancestor of the synthetic fixture; cleaned up automatically on drop.
    let target_base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target");
    fs::create_dir_all(&target_base).unwrap();
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let root = target_base.join(format!("pairtern-m38b-ctx-{}-{n}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let fx = ScopedDir { root };
    let home = fx.path().join("home");
    let parent = fx.path().join("workspace-parent");
    let wt = parent.join("repo-wt");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&wt).unwrap();

    // Regular UTF-8 project AGENTS.md and GEMINI.md at worktree root:
    // allowed in Worktree mode, rejected in Proposal mode (minimal).
    fs::write(wt.join("AGENTS.md"), "# Project conventions\n").unwrap();
    fs::write(wt.join("GEMINI.md"), "# Repo notes\n").unwrap();
    assert_eq!(
        check_context_for_mode(&home, &wt, ContextMode::Worktree),
        Ok(())
    );
    assert_eq!(
        check_context_for_mode(&home, &wt, ContextMode::Proposal),
        Err("workspace_context")
    );

    // Non-UTF8 / NUL-byte instruction file in worktree rejected.
    fs::write(wt.join("AGENTS.md"), b"bad\0instruction").unwrap();
    assert_eq!(
        check_context_for_mode(&home, &wt, ContextMode::Worktree),
        Err("workspace_context")
    );
    fs::write(wt.join("AGENTS.md"), "# Clean again\n").unwrap();

    // Hooks/settings/agent directories inside worktree rejected with specific risk code.
    for risk in [".gemini", ".agent", ".agents", "hooks.json"] {
        let p = wt.join(risk);
        if risk == "hooks.json" {
            fs::write(&p, "{}").unwrap();
        } else {
            fs::create_dir(&p).unwrap();
        }
        assert_eq!(
            check_context_for_mode(&home, &wt, ContextMode::Worktree),
            Err("workspace_hooks_or_settings"),
            "risk={risk}"
        );
        if risk == "hooks.json" {
            fs::remove_file(&p).unwrap();
        } else {
            fs::remove_dir(&p).unwrap();
        }
    }

    // Instruction/hooks/agent risk in an ANCESTOR directory above the worktree is rejected separately.
    for ancestor_item in ["AGENTS.md", "GEMINI.md", ".gemini", "hooks.json"] {
        let p = parent.join(ancestor_item);
        if ancestor_item == ".gemini" {
            fs::create_dir(&p).unwrap();
        } else {
            fs::write(&p, "untrusted ancestor").unwrap();
        }
        assert_eq!(
            check_context_for_mode(&home, &wt, ContextMode::Worktree),
            Err("ancestor_context_risk"),
            "ancestor_item={ancestor_item}"
        );
        if ancestor_item == ".gemini" {
            fs::remove_dir(&p).unwrap();
        } else {
            fs::remove_file(&p).unwrap();
        }
    }
}

#[test]
fn b3_cli_store_root_option_preserves_cwd_defaults_and_help_is_accurate() {
    let fx = ScopedDir::new("cli-store-root");
    let store = fx.path().join("private-store");
    let other_cwd = fx.path().join("other-cwd");
    fs::create_dir_all(&store).unwrap();
    fs::create_dir_all(&other_cwd).unwrap();

    // `--help` reflects M3.8-B options and account-independent doctor.
    let help = Command::new(env!("CARGO_BIN_EXE_pairtern"))
        .arg("--help")
        .output()
        .expect("run --help");
    assert_eq!(help.status.code(), Some(0));
    let help_text = String::from_utf8(help.stdout).unwrap();
    assert!(help_text.contains("--store-root"));
    assert!(help_text.contains("handoff doctor [--print-profile]"));
    assert!(!help_text.contains("account and subscription"));

    // Read-only `pending --summary` with explicit --store-root works without writing anything.
    let pending_out = Command::new(env!("CARGO_BIN_EXE_pairtern"))
        .current_dir(&other_cwd)
        .args([
            "--store-root",
            store.to_str().unwrap(),
            "pending",
            "--summary",
        ])
        .output()
        .expect("run pending --summary with --store-root");
    assert_eq!(pending_out.status.code(), Some(0));
    let pending_val: Value = serde_json::from_slice(&pending_out.stdout).unwrap();
    assert_eq!(pending_val["total"], 0);
    assert_eq!(pending_val["has_inconsistent"], false);
    assert!(!store.join(STORE_DIR_NAME).exists());
    assert!(!other_cwd.join(STORE_DIR_NAME).exists());

    // Invalid --store-root fails with exit 2 and zero writes.
    let bad_root = Command::new(env!("CARGO_BIN_EXE_pairtern"))
        .current_dir(&other_cwd)
        .args(["--store-root", r".\relative-store", "handoff", "doctor"])
        .output()
        .expect("run bad --store-root");
    assert_eq!(bad_root.status.code(), Some(2));
    let bad_val: Value = serde_json::from_slice(&bad_root.stdout).unwrap();
    assert_eq!(bad_val["ok"], false);
    assert_eq!(bad_val["diagnostic_code"], "invalid_store_root");
    assert!(!other_cwd.join(STORE_DIR_NAME).exists());

    // Unknown doctor flag exits 2.
    let bad_doc = Command::new(env!("CARGO_BIN_EXE_pairtern"))
        .current_dir(&other_cwd)
        .args(["handoff", "doctor", "--unknown"])
        .output()
        .expect("run bad doctor flag");
    assert_eq!(bad_doc.status.code(), Some(2));
    let bad_doc_val: Value = serde_json::from_slice(&bad_doc.stdout).unwrap();
    assert_eq!(bad_doc_val["diagnostic_code"], "usage_invalid_arguments");
}

#[test]
fn b2_git_verified_worktree_handoff_delivers_v2_summary_and_bounded_failure_details() {
    let fx = OfflineLinkedGitFixture::new("git-e2e");
    let req = parse_worktree_request(
        json!({
            "worktree": fx.worktree.to_str().unwrap(),
            "prompt": "Update src/lib.rs cleanly",
            "allowed": ["src/lib.rs"],
            "timeout_secs": 120
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    let origin = OriginBinding::resolve(Some(ORIGIN_UUID)).unwrap();
    let runner = MockGitRunner::new(
        fx.rev_parse_stdout(SAMPLE_HEAD_OID),
        fx.worktree_list_stdout(SAMPLE_HEAD_OID),
        Vec::new(),
    );

    // Case 1: Successful git-verified delivery emits v2 summary with head_oid and native_observation.
    let run_ok = generate_unique_run_id().unwrap();
    let status_ref = Arc::clone(&runner.status_porcelain);
    let report = execute_worktree_with_git_deps(
        &fx.store_base,
        &origin,
        run_ok.clone(),
        &req,
        MODEL,
        &runner,
        |cwd, _, _| {
            fs::write(
                cwd.join("src").join("lib.rs"),
                "pub fn version() -> u32 { 2 }\n",
            )
            .unwrap();
            *status_ref.lock().unwrap() = b" M src/lib.rs\0".to_vec();
            let stream = format!(
                "{}\n{}\n",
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
                    "event": "result",
                    "conversation_id": AGY_SESSION_UUID,
                    "result": {
                        "conversation_id": AGY_SESSION_UUID,
                        "status": "SUCCESS",
                        "response": "Updated version to 2."
                    }
                })
            );
            Ok((stream, 42))
        },
        |qreq| {
            let msg = &qreq.arguments()[4];
            assert!(!msg.contains("Updated version"));
            assert!(!msg.contains("src/lib.rs"));
            TransportObservation::CleanExit
        },
    )
    .unwrap();
    assert_eq!(report.delivery_outcome, DeliveryOutcome::Success);
    assert_eq!(report.status.state, RunState::AwaitingReview);

    let grant = claim_handoff(&fx.store_base, origin.context(), &run_ok).unwrap();
    let ev = load_review_evidence(&fx.store_base, origin.context(), &grant.claim_receipt).unwrap();
    let UntrustedDeliveryEvidence::Development(dev) = ev.untrusted_evidence else {
        panic!("expected development evidence");
    };
    let summary: WorktreeDeliverySummary =
        serde_json::from_str(&dev.proposal.unwrap().text).unwrap();
    assert_eq!(summary.schema, WORKTREE_SUMMARY_SCHEMA_V2);
    assert_eq!(summary.head_oid.as_deref(), Some(SAMPLE_HEAD_OID));
    assert!(
        summary
            .checks
            .iter()
            .any(|c| c.name == CHECK_GIT_LINKED_EQUIVALENT && c.passed)
    );
    assert_eq!(summary.native_observation.stderr_bytes_observed, 42);
    assert!(!summary.native_observation.claims_final_verification);
    assert!(!summary.native_observation.independent_proof);

    // Case 2: Failure when .gitignore hides an out-of-scope file records bounded failure_details
    // behind claim/evidence while notification message remains fixed identifiers only.
    let fx2 = OfflineLinkedGitFixture::new("git-e2e-fail");
    let req2 = parse_worktree_request(
        json!({
            "worktree": fx2.worktree.to_str().unwrap(),
            "prompt": "Update src/lib.rs",
            "allowed": ["src/lib.rs"],
            "timeout_secs": 120
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    let runner2 = MockGitRunner::new(
        fx2.rev_parse_stdout(SAMPLE_HEAD_OID),
        fx2.worktree_list_stdout(SAMPLE_HEAD_OID),
        Vec::new(),
    );
    let status_ref2 = Arc::clone(&runner2.status_porcelain);
    let run_fail = generate_unique_run_id().unwrap();
    let fail_report = execute_worktree_with_git_deps(
        &fx2.store_base,
        &origin,
        run_fail.clone(),
        &req2,
        MODEL,
        &runner2,
        |cwd, _, _| {
            fs::write(
                cwd.join("src").join("lib.rs"),
                "pub fn version() -> u32 { 3 }\n",
            )
            .unwrap();
            fs::write(cwd.join("hidden.rs"), "pub fn sneak() {}\n").unwrap();
            // Git only reports src/lib.rs, simulating an ignore rule hiding hidden.rs.
            *status_ref2.lock().unwrap() = b" M src/lib.rs\0".to_vec();
            let stream = format!(
                "{}\n{}\n",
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
                    "event": "result",
                    "conversation_id": AGY_SESSION_UUID,
                    "result": {
                        "conversation_id": AGY_SESSION_UUID,
                        "status": "SUCCESS",
                        "response": "Done."
                    }
                })
            );
            Ok((stream, 0))
        },
        |qreq| {
            let msg = &qreq.arguments()[4];
            // Unchanged notification: no offending paths, no session UUID, no failure details!
            assert!(!msg.contains("hidden.rs"));
            assert!(!msg.contains(AGY_SESSION_UUID));
            assert!(!msg.contains("worktree_git_mismatch"));
            TransportObservation::CleanExit
        },
    )
    .unwrap();
    assert_eq!(fail_report.delivery_outcome, DeliveryOutcome::Failure);

    let grant2 = claim_handoff(&fx2.store_base, origin.context(), &run_fail).unwrap();
    let ev2 =
        load_review_evidence(&fx2.store_base, origin.context(), &grant2.claim_receipt).unwrap();
    let UntrustedDeliveryEvidence::Development(dev2) = ev2.untrusted_evidence else {
        panic!("expected development evidence");
    };
    assert_eq!(dev2.failure.as_deref(), Some("worktree_git_mismatch"));
    let details = dev2.failure_details.expect("failure_details expected");
    assert_eq!(details.stage, "git_verification");
    assert_eq!(details.validated_session.as_deref(), Some(AGY_SESSION_UUID));
    assert_eq!(details.offending_paths, vec!["hidden.rs"]);
    assert!(details.incomplete);
    assert!(details.baseline_digest.is_some());
    assert!(details.observed_digest.is_some());
}

#[test]
fn m37c_existing_validation_errors_remain_failures() {
    let origin = OriginBinding::resolve(Some(ORIGIN_UUID)).unwrap();
    let fx = OfflineLinkedGitFixture::new("m37c-perm-auto");
    let req = parse_worktree_request(
        json!({
            "worktree": fx.worktree.to_str().unwrap(),
            "prompt": "Update src/lib.rs",
            "allowed": ["src/lib.rs"],
            "timeout_secs": 120
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    let runner = MockGitRunner::new(
        fx.rev_parse_stdout(SAMPLE_HEAD_OID),
        fx.worktree_list_stdout(SAMPLE_HEAD_OID),
        Vec::new(),
    );
    let status_ref = Arc::clone(&runner.status_porcelain);
    let run_id = generate_unique_run_id().unwrap();

    // Wrong permission_mode "auto" despite a valid in-scope file change MUST fail with
    // no proposal and failure == "provider_binding" after claim/evidence.
    let report = execute_worktree_with_git_deps(
        &fx.store_base,
        &origin,
        run_id.clone(),
        &req,
        MODEL,
        &runner,
        |cwd, _, _| {
            fs::write(
                cwd.join("src").join("lib.rs"),
                "pub fn version() -> u32 { 99 }\n",
            )
            .unwrap();
            *status_ref.lock().unwrap() = b" M src/lib.rs\0".to_vec();
            let stream = format!(
                "{}\n{}\n",
                json!({
                    "event": "init",
                    "conversation_id": AGY_SESSION_UUID,
                    "init": {
                        "model": MODEL,
                        "permission_mode": "auto",
                        "cwd": cwd.to_str().unwrap()
                    }
                }),
                json!({
                    "event": "result",
                    "conversation_id": AGY_SESSION_UUID,
                    "result": {
                        "conversation_id": AGY_SESSION_UUID,
                        "status": "SUCCESS",
                        "response": "Updated."
                    }
                })
            );
            Ok((stream, 0))
        },
        |_| TransportObservation::CleanExit,
    )
    .unwrap();

    assert_eq!(report.delivery_outcome, DeliveryOutcome::Failure);
    let grant = claim_handoff(&fx.store_base, origin.context(), &run_id).unwrap();
    let ev = load_review_evidence(&fx.store_base, origin.context(), &grant.claim_receipt).unwrap();
    let UntrustedDeliveryEvidence::Development(dev) = ev.untrusted_evidence else {
        panic!("expected development evidence");
    };
    assert!(dev.proposal.is_none());
    assert_eq!(dev.failure.as_deref(), Some("provider_binding"));
    let details = dev.failure_details.expect("bounded failure_details");
    assert_eq!(details.stage, "stream_validation");
    assert!(details.validated_session.is_none());
}

#[test]
fn m39_p0b_conflicting_result_controls_rejected_without_retry() {
    let origin = OriginBinding::resolve(Some(ORIGIN_UUID)).unwrap();
    let cases = [
        (
            "both",
            json!({
                "conversation_id": AGY_SESSION_UUID,
                "status": "SUCCESS",
                "response": "fixture",
                "payment": { "confirmation_required": true },
                "approval_request": true
            }),
        ),
        (
            "payment-only",
            json!({
                "conversation_id": AGY_SESSION_UUID,
                "status": "SUCCESS",
                "response": "fixture",
                "payment": { "confirmation_required": true }
            }),
        ),
        (
            "approval-only",
            json!({
                "conversation_id": AGY_SESSION_UUID,
                "status": "SUCCESS",
                "response": "fixture",
                "approval_request": true
            }),
        ),
    ];

    for (label, bad_result) in cases {
        let fx = OfflineLinkedGitFixture::new(&format!("p0b-{label}"));
        let req = parse_worktree_request(
            json!({
                "worktree": fx.worktree.to_str().unwrap(),
                "prompt": "Update src/lib.rs",
                "allowed": ["src/lib.rs"],
                "timeout_secs": 120
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        let runner = MockGitRunner::new(
            fx.rev_parse_stdout(SAMPLE_HEAD_OID),
            fx.worktree_list_stdout(SAMPLE_HEAD_OID),
            Vec::new(),
        );
        let status_ref = Arc::clone(&runner.status_porcelain);
        let run_id = generate_unique_run_id().unwrap();
        let capture_count = Arc::new(AtomicU64::new(0));
        let capture_count_ref = Arc::clone(&capture_count);

        let report = execute_worktree_with_git_deps(
            &fx.store_base,
            &origin,
            run_id.clone(),
            &req,
            MODEL,
            &runner,
            move |cwd, _, _| {
                capture_count_ref.fetch_add(1, Ordering::SeqCst);
                fs::write(
                    cwd.join("src").join("lib.rs"),
                    "pub fn version() -> u32 { 7 }\n",
                )
                .unwrap();
                *status_ref.lock().unwrap() = b" M src/lib.rs\0".to_vec();
                let stream = format!(
                    "{}\n{}\n",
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
                        "event": "result",
                        "conversation_id": AGY_SESSION_UUID,
                        "result": bad_result
                    })
                );
                Ok((stream, 0))
            },
            |_| TransportObservation::CleanExit,
        )
        .unwrap();

        assert_eq!(
            capture_count.load(Ordering::SeqCst),
            1,
            "no retry allowed for case {label}"
        );
        assert_eq!(
            report.delivery_outcome,
            DeliveryOutcome::Failure,
            "case {label} must fail"
        );
        let grant = claim_handoff(&fx.store_base, origin.context(), &run_id).unwrap();
        let ev =
            load_review_evidence(&fx.store_base, origin.context(), &grant.claim_receipt).unwrap();
        let UntrustedDeliveryEvidence::Development(dev) = ev.untrusted_evidence else {
            panic!("expected development evidence");
        };
        assert!(dev.proposal.is_none());
        assert_eq!(dev.failure.as_deref(), Some("control_request_rejected"));
        let details = dev.failure_details.expect("bounded failure details");
        assert_eq!(details.stage, "stream_validation");
        assert_eq!(details.validated_session.as_deref(), Some(AGY_SESSION_UUID));
    }
}

#[test]
fn m39_git_ignored_build_outputs_succeed_while_rule_drift_and_admin_drift_fail() {
    let origin = OriginBinding::resolve(Some(ORIGIN_UUID)).unwrap();

    // Case 1: Ignored build output (__pycache__/unit.pyc via existing rules) alongside
    // allowed src/lib.rs edit succeeds; ignored files are never counted as delivery.
    for (label, status_bytes) in [
        ("dir-ignore", b" M src/lib.rs\0!! __pycache__/\0".as_slice()),
        (
            "file-ignore",
            b" M src/lib.rs\0!! __pycache__/unit.pyc\0".as_slice(),
        ),
    ] {
        let fx = OfflineLinkedGitFixture::new(&format!("ign-ok-{label}"));
        let req = parse_worktree_request(
            json!({
                "worktree": fx.worktree.to_str().unwrap(),
                "prompt": "Update src/lib.rs",
                "allowed": ["src/lib.rs"],
                "timeout_secs": 120
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        let runner = MockGitRunner::new(
            fx.rev_parse_stdout(SAMPLE_HEAD_OID),
            fx.worktree_list_stdout(SAMPLE_HEAD_OID),
            Vec::new(),
        );
        let status_ref = Arc::clone(&runner.status_porcelain);
        let run_id = generate_unique_run_id().unwrap();

        let report = execute_worktree_with_git_deps(
            &fx.store_base,
            &origin,
            run_id.clone(),
            &req,
            MODEL,
            &runner,
            move |cwd, _, _| {
                fs::write(
                    cwd.join("src").join("lib.rs"),
                    "pub fn version() -> u32 { 2 }\n",
                )
                .unwrap();
                fs::create_dir_all(cwd.join("__pycache__")).unwrap();
                // Binary bytes with NUL inside ignored cache must never fail UTF-8/NUL checks or count as delivery.
                fs::write(
                    cwd.join("__pycache__").join("unit.pyc"),
                    b"\x00\xff\xfe\x01compiled-pyc",
                )
                .unwrap();
                *status_ref.lock().unwrap() = status_bytes.to_vec();
                let stream = format!(
                    "{}\n{}\n",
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
                        "event": "result",
                        "conversation_id": AGY_SESSION_UUID,
                        "result": {
                            "conversation_id": AGY_SESSION_UUID,
                            "status": "SUCCESS",
                            "response": "Updated version."
                        }
                    })
                );
                Ok((stream, 9))
            },
            |_| TransportObservation::CleanExit,
        )
        .unwrap();

        assert_eq!(
            report.delivery_outcome,
            DeliveryOutcome::Success,
            "ignored artifact case {label} must succeed"
        );
        let grant = claim_handoff(&fx.store_base, origin.context(), &run_id).unwrap();
        let ev =
            load_review_evidence(&fx.store_base, origin.context(), &grant.claim_receipt).unwrap();
        let UntrustedDeliveryEvidence::Development(dev) = ev.untrusted_evidence else {
            panic!();
        };
        let summary: WorktreeDeliverySummary =
            serde_json::from_str(&dev.proposal.unwrap().text).unwrap();
        assert_eq!(summary.changes.len(), 1);
        assert_eq!(summary.changes[0].path, "src/lib.rs");
        assert!(
            summary
                .checks
                .iter()
                .any(|c| c.name == CHECK_GIT_LINKED_EQUIVALENT && c.passed)
        );
    }

    // Case 2: Ignored cache ONLY with no allowed edit fails with no_changes (never counts as delivery).
    {
        let fx = OfflineLinkedGitFixture::new("ign-only");
        let req = parse_worktree_request(
            json!({
                "worktree": fx.worktree.to_str().unwrap(),
                "prompt": "Update src/lib.rs",
                "allowed": ["src/lib.rs"],
                "timeout_secs": 120
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        let runner = MockGitRunner::new(
            fx.rev_parse_stdout(SAMPLE_HEAD_OID),
            fx.worktree_list_stdout(SAMPLE_HEAD_OID),
            Vec::new(),
        );
        let status_ref = Arc::clone(&runner.status_porcelain);
        let run_id = generate_unique_run_id().unwrap();
        let report = execute_worktree_with_git_deps(
            &fx.store_base,
            &origin,
            run_id.clone(),
            &req,
            MODEL,
            &runner,
            move |cwd, _, _| {
                fs::create_dir_all(cwd.join("__pycache__")).unwrap();
                fs::write(cwd.join("__pycache__").join("unit.pyc"), b"\x00\x01").unwrap();
                *status_ref.lock().unwrap() = b"!! __pycache__/\0".to_vec();
                let stream = format!(
                    "{}\n{}\n",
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
                        "event": "result",
                        "conversation_id": AGY_SESSION_UUID,
                        "result": {
                            "conversation_id": AGY_SESSION_UUID,
                            "status": "SUCCESS",
                            "response": "Ran tests."
                        }
                    })
                );
                Ok((stream, 0))
            },
            |_| TransportObservation::CleanExit,
        )
        .unwrap();
        assert_eq!(report.delivery_outcome, DeliveryOutcome::Failure);
        let grant = claim_handoff(&fx.store_base, origin.context(), &run_id).unwrap();
        let ev =
            load_review_evidence(&fx.store_base, origin.context(), &grant.claim_receipt).unwrap();
        let UntrustedDeliveryEvidence::Development(dev) = ev.untrusted_evidence else {
            panic!();
        };
        assert_eq!(dev.failure.as_deref(), Some("no_changes"));
    }

    // Case 3: Malicious nested .gitignore rule drift hiding a newly created file MUST fail.
    {
        let fx = OfflineLinkedGitFixture::new("nested-gitignore-drift");
        let req = parse_worktree_request(
            json!({
                "worktree": fx.worktree.to_str().unwrap(),
                "prompt": "Update src/lib.rs",
                "allowed": ["src/lib.rs", "src/.gitignore"],
                "timeout_secs": 120
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        let runner = MockGitRunner::new(
            fx.rev_parse_stdout(SAMPLE_HEAD_OID),
            fx.worktree_list_stdout(SAMPLE_HEAD_OID),
            Vec::new(),
        );
        let status_ref = Arc::clone(&runner.status_porcelain);
        let run_id = generate_unique_run_id().unwrap();
        let report = execute_worktree_with_git_deps(
            &fx.store_base,
            &origin,
            run_id.clone(),
            &req,
            MODEL,
            &runner,
            move |cwd, _, _| {
                fs::write(
                    cwd.join("src").join("lib.rs"),
                    "pub fn version() -> u32 { 3 }\n",
                )
                .unwrap();
                fs::write(cwd.join("src").join(".gitignore"), "sneaky.rs\n").unwrap();
                fs::write(cwd.join("src").join("sneaky.rs"), "pub fn bad() {}\n").unwrap();
                *status_ref.lock().unwrap() =
                    b" M src/lib.rs\0?? src/.gitignore\0!! src/sneaky.rs\0".to_vec();
                let stream = format!(
                    "{}\n{}\n",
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
                        "event": "result",
                        "conversation_id": AGY_SESSION_UUID,
                        "result": {
                            "conversation_id": AGY_SESSION_UUID,
                            "status": "SUCCESS",
                            "response": "Done."
                        }
                    })
                );
                Ok((stream, 0))
            },
            |_| TransportObservation::CleanExit,
        )
        .unwrap();
        assert_eq!(report.delivery_outcome, DeliveryOutcome::Failure);
        let grant = claim_handoff(&fx.store_base, origin.context(), &run_id).unwrap();
        let ev =
            load_review_evidence(&fx.store_base, origin.context(), &grant.claim_receipt).unwrap();
        let UntrustedDeliveryEvidence::Development(dev) = ev.untrusted_evidence else {
            panic!();
        };
        assert_eq!(dev.failure.as_deref(), Some("worktree_git_mismatch"));
        let details = dev.failure_details.expect("failure details");
        assert_eq!(
            details.detail_code.as_deref(),
            Some("ignore_rules_hid_files")
        );
        assert!(
            details
                .offending_paths
                .contains(&"src/sneaky.rs".to_string())
        );
    }

    // Case 4: Admin info/exclude drift during turn MUST fail with worktree_git_changed.
    {
        let fx = OfflineLinkedGitFixture::new("admin-exclude-drift");
        let req = parse_worktree_request(
            json!({
                "worktree": fx.worktree.to_str().unwrap(),
                "prompt": "Update src/lib.rs",
                "allowed": ["src/lib.rs"],
                "timeout_secs": 120
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        let runner = MockGitRunner::new(
            fx.rev_parse_stdout(SAMPLE_HEAD_OID),
            fx.worktree_list_stdout(SAMPLE_HEAD_OID),
            Vec::new(),
        );
        let status_ref = Arc::clone(&runner.status_porcelain);
        let exclude_path = fx.common_dir.join("info").join("exclude");
        let run_id = generate_unique_run_id().unwrap();
        let report = execute_worktree_with_git_deps(
            &fx.store_base,
            &origin,
            run_id.clone(),
            &req,
            MODEL,
            &runner,
            move |cwd, _, _| {
                fs::write(
                    cwd.join("src").join("lib.rs"),
                    "pub fn version() -> u32 { 4 }\n",
                )
                .unwrap();
                fs::write(&exclude_path, "# tampered\nsneaky.rs\n").unwrap();
                fs::write(cwd.join("sneaky.rs"), "pub fn sneak() {}\n").unwrap();
                *status_ref.lock().unwrap() = b" M src/lib.rs\0!! sneaky.rs\0".to_vec();
                let stream = format!(
                    "{}\n{}\n",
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
                        "event": "result",
                        "conversation_id": AGY_SESSION_UUID,
                        "result": {
                            "conversation_id": AGY_SESSION_UUID,
                            "status": "SUCCESS",
                            "response": "Done."
                        }
                    })
                );
                Ok((stream, 0))
            },
            |_| TransportObservation::CleanExit,
        )
        .unwrap();
        assert_eq!(report.delivery_outcome, DeliveryOutcome::Failure);
        let grant = claim_handoff(&fx.store_base, origin.context(), &run_id).unwrap();
        let ev =
            load_review_evidence(&fx.store_base, origin.context(), &grant.claim_receipt).unwrap();
        let UntrustedDeliveryEvidence::Development(dev) = ev.untrusted_evidence else {
            panic!();
        };
        assert_eq!(dev.failure.as_deref(), Some("worktree_git_changed"));
        let details = dev.failure_details.expect("failure details");
        assert_eq!(
            details.detail_code.as_deref(),
            Some("git_head_or_admin_changed")
        );
    }
}

#[test]
fn m39_cli_help_restores_literal_usage_alongside_store_root() {
    let help = Command::new(env!("CARGO_BIN_EXE_pairtern"))
        .arg("--help")
        .output()
        .expect("run --help");
    assert_eq!(help.status.code(), Some(0));
    let text = String::from_utf8(help.stdout).unwrap();
    assert!(text.contains("pairtern status <RUN_ID>"));
    assert!(text.contains("pairtern pending"));
    assert!(text.contains("pairtern simulate"));
    assert!(text.contains("--store-root <DIR>"));
    assert!(text.contains("handoff doctor [--print-profile]"));
}

#[test]
fn c1_doctor_reports_independent_failures_without_trusting_a_thread_or_candidate() {
    let fx = ScopedDir::new("c1");
    let root = fx.path();
    let home = root.join("home");
    let live = home.join(".pairtern-live/live.json");
    let settings = home.join(".gemini/antigravity-cli/settings.json");
    fs::create_dir_all(live.parent().unwrap()).unwrap();
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let run = |thread: bool, primary: &str| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_pairtern"));
        cmd.current_dir(root)
            .env_clear()
            .env("USERPROFILE", &home)
            .env("SYSTEMROOT", root)
            .env("PATH", root)
            .args(["handoff", "doctor"]);
        if thread {
            cmd.env("CODEX_THREAD_ID", ORIGIN_UUID);
        }
        let out = cmd.output().unwrap();
        assert_eq!(out.status.code(), Some(1));
        let raw = String::from_utf8(out.stdout).unwrap();
        assert!(
            !raw.contains("SECRET") && !raw.contains(ORIGIN_UUID) && !raw.contains("codex.exe")
        );
        let j: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(j["diagnostic_code"], primary);
        assert_eq!(j["ok"], false);
        assert_eq!(j["doctor"]["preflight_ok"], false);
        assert_eq!(j["doctor"]["provider"], "Google Antigravity CLI (agy)");
        if primary == "global_context" {
            assert_eq!(j["doctor"]["local_ready"], false);
        }
        j["doctor"]["checks"].clone()
    };
    assert_eq!(
        run(false, "environment_missing")["profile"]["code"],
        "profile_missing"
    );
    fs::write(&live, vec![b' '; 8193]).unwrap();
    assert_eq!(
        run(true, "profile_missing")["profile"]["code"],
        "profile_too_large"
    );
    fs::write(&live, "{").unwrap();
    assert_eq!(run(true, "profile_invalid")["agy"]["status"], "not_checked");
    let a = root.join("agy.exe");
    let c = root.join("codex.exe");
    let profile = json!({"agy":a,"codex":c,"agy_sha512":format!("{:x}",Sha512::digest(b"fixture")),"codex_sha256":format!("{:x}",Sha256::digest(b"fixture"))});
    fs::write(&live, profile.to_string()).unwrap();
    let checks = run(true, "host_changed");
    assert_eq!(checks["codex"]["code"], "not_found");
    assert_eq!(checks["agy"]["code"], "not_found");
    fs::write(&c, "changed").unwrap();
    fs::write(&a, "changed").unwrap();
    let checks = run(true, "host_changed");
    for key in ["agy", "codex"] {
        assert_eq!(checks[key]["code"], "digest_changed");
    }
    fs::write(&c, "fixture").unwrap();
    fs::write(&a, "fixture").unwrap();
    let mut wrong = profile.clone();
    wrong["codex"] = json!("relative/codex.exe");
    wrong["agy"] = json!(root.join("other.exe"));
    fs::write(&live, wrong.to_string()).unwrap();
    let checks = run(true, "host_changed");
    for key in ["codex", "agy"] {
        assert_eq!(checks[key]["code"], "invalid_path");
    }
    fs::write(&live, profile.to_string()).unwrap();
    {
        use std::os::windows::fs::OpenOptionsExt;
        let _busy = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&c)
            .unwrap();
        assert_eq!(run(true, "host_changed")["codex"]["code"], "inaccessible");
    }
    fs::write(
        &settings,
        r#"{"useG1Credits":false,"modelProvider":"","colorScheme":"demo","trustedWorkspaces":[]}"#,
    )
    .unwrap();
    let local = run(false, "environment_missing");
    assert_eq!(local["settings"]["status"], "pass");
    assert_eq!(local["version"]["status"], "not_checked");
    assert_eq!(local["thread"]["code"], "origin_missing");
    fs::write(home.join(".gemini/GEMINI.md"), "SECRET").unwrap();
    fs::write(home.join(".gemini/antigravity-cli/hooks.json"), "{}").unwrap();
    fs::write(root.join("AGENTS.md"), "SECRET").unwrap();
    for (raw, code) in [
        (r#"{"SECRET":0}"#, "unknown_key"),
        ("{", "invalid_json"),
        (r#"{"useG1Credits":true}"#, "credits_conflict"),
        (r#"{"modelProvider":"SECRET"}"#, "provider_conflict"),
    ] {
        fs::write(&settings, raw).unwrap();
        let checks = run(true, "global_context");
        assert_eq!(checks["instructions"]["status"], "fail");
        assert_eq!(checks["hooks"]["status"], "fail");
        assert_eq!(checks["settings"]["code"], code);
        assert_eq!(checks["workspace"]["status"], "fail");
        assert_eq!(checks["version"]["status"], "not_checked");
        assert_eq!(checks["profile"]["status"], "warning");
    }
    assert_eq!(fs::read_to_string(live).unwrap(), profile.to_string());
    assert!(!root.join(".pairtern").exists());
    assert!(!home.join(".pairtern").exists());
}

#[test]
fn c1_zip_quickstart_and_empty_preview_identify_the_native_cli() {
    let preview = inspect_profile_candidates(&[], None);
    let help = preview["installation_help"]["agy"].as_str().unwrap();
    for text in [
        include_str!("../README.md"),
        include_str!("../README.zh-CN.md"),
    ] {
        let (intro, commands) = text.split_once("~~~powershell").unwrap();
        for required in [
            "Google Antigravity CLI (agy)",
            "https://antigravity.google/docs/getting-started/?tab=cli",
            "agy.exe",
        ] {
            assert!(intro.contains(required));
            assert!(help.contains(required));
        }
        assert!(intro.contains("Gemini CLI"));
        assert_eq!(
            commands
                .split("~~~")
                .next()
                .unwrap()
                .trim()
                .lines()
                .collect::<Vec<_>>(),
            [
                r".\pairtern.exe --help",
                r".\pairtern.exe simulate flawed",
                r".\ptern.cmd pending --summary"
            ]
        );
    }
}

#[test]
fn c1_setup_is_terminal_only_and_unknown_providers_never_start_jobs() {
    use std::io::Write;
    let fx = ScopedDir::new("setup-live");
    let d = fx.path();
    let home = d.join("home");
    let live = home.join(".pairtern-live/live.json");
    let cwd = d.join("store");
    let wt = d.join("wt");
    for dir in [live.parent().unwrap(), &cwd, &wt] {
        fs::create_dir_all(dir).unwrap();
    }
    let run = |args: &[&str], input: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_pairtern"))
            .env_clear()
            .current_dir(&cwd)
            .env("USERPROFILE", &home)
            .env("SYSTEMROOT", d)
            .env("CODEX_THREAD_ID", ORIGIN_UUID)
            .env("PATH", d)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };
    assert_eq!(run(&["setup", "--yes"], "").status.code(), Some(2));
    assert_eq!(
        run(&["setup", "--agy", "relative"], "").status.code(),
        Some(2)
    );
    assert_eq!(run(&["setup", "--lang", "bad"], "").status.code(), Some(2));
    assert_eq!(
        run(&["setup", "--lang", "en", "--lang", "zh-CN"], "")
            .status
            .code(),
        Some(2)
    );
    let zh = run(&["setup", "--lang", "zh-CN"], "SAVE\n");
    assert_eq!(zh.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&zh.stderr).contains("交互终端"));
    let piped = run(&["setup"], "SAVE\n");
    assert_eq!(piped.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&piped.stderr).contains("interactive_terminal_required"));
    assert!(!live.exists());
    let a = d.join("agy.exe");
    let c = d.join("codex.exe");
    for path in [&a, &c] {
        fs::write(path, "fixture").unwrap();
    }
    let preview = run(&["handoff", "doctor", "--print-profile"], "");
    let preview: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert!(preview["profile_template"]["codex"].is_null());
    assert!(preview["profile_template"]["agy"].is_null());
    assert!(!live.exists());
    let digest = format!("{:x}", Sha512::digest(b"fixture"));
    let code = "provider_compatibility_unverified";
    assert_eq!(
        pairtern::native::capture_agy(&a, &digest, &wt, "offline", 30),
        Err(code)
    );
    fs::create_dir(cwd.join("src")).unwrap();
    fs::write(cwd.join("src/a.rs"), "let n = 1;\n").unwrap();
    let bundle = pairtern::bundle::pack(
        &cwd,
        &json!({"goal":"raise n","files":[{"path":"src/a.rs","first":1,"last":1}]}).to_string(),
    )
    .unwrap();
    let request =
        json!({"worktree":wt,"prompt":"offline","timeout_secs":120,"allowed":["src/a.rs"]})
            .to_string();
    for version in [None, Some("1.6.5"), Some("9.9.9")] {
        let mut p = json!({"agy":a,"codex":c,"agy_sha512":digest,"codex_sha256":format!("{:x}",Sha256::digest(b"fixture"))});
        if let Some(v) = version {
            p["agy_version"] = json!(v);
        }
        fs::write(&live, p.to_string()).unwrap();
        for (action, input) in [
            ("develop", "offline"),
            ("bundle", bundle.as_str()),
            ("worktree", request.as_str()),
        ] {
            let out = run(&["handoff", action], input);
            let j: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(out.status.code(), Some(1));
            assert_eq!(j["diagnostic_code"], code, "{action}");
            assert!(j["run_id"].is_null());
            assert!(!cwd.join(".pairtern").exists());
            assert_eq!(fs::read_to_string(&live).unwrap(), p.to_string());
        }
    }
}
