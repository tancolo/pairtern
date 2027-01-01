use std::collections::BTreeSet;
use std::env;
use std::fmt;
use std::io::{self, Read};
use std::path::Path;
use std::process::ExitCode;

use pairtern::trusted::{OriginBinding, StartError};
use pairtern::{
    ClaimReceipt, DeliveryOutcome, Digest, EventId, ExternalReviewSubmission, FailureDetail,
    HandoffError, HandoffStartOptions, HandoffStartReport, HostError, MessageId, NonEmptyText,
    NotificationReceiptState, NotificationReceiptStatus, ProtocolError, ResolutionDecision, RunId,
    RunState, RunStatus, SafeReasonCode, SimulationScenario, SuccessCandidate, TaskId, Timestamp,
    UncertainReason, UntrustedDeliveryEvidence, claim_handoff, finish_handoff,
    inspect_handoff_notification, load_review_evidence,
};
use serde::de::{self, DeserializeOwned, DeserializeSeed, Deserializer, MapAccess, Visitor};
use serde::{Deserialize, Serialize};

const MAX_STDIN_BYTES: usize = 64 * 1024;
const DUP_KEY_MARKER: &str = "duplicate_json_key";
const FALLBACK_ERROR_JSON: &str = "{\"ok\":false,\"action\":\"handoff\",\"run_id\":null,\"delivery_outcome\":\"unknown\",\"notification_status\":\"unknown\",\"review_status\":\"unknown\",\"ack_status\":\"unknown\",\"diagnostic_code\":\"serialization_error\"}";

const UNKNOWN_STATUS: &str = "unknown";

enum OriginEnv {
    Missing,
    NonUtf8,
    Value(String),
}

enum ParsedHandoffAction {
    Start(SimulationScenario),
    Inspect(RunId),
    Claim(RunId),
    Evidence(RunId),
    Finish(RunId),
}

enum StartDispatchError {
    #[cfg(any(not(windows), test))]
    PlatformUnsupported,
    Start(StartError),
}

enum StdinError {
    Io,
    TooLarge,
    InvalidUtf8,
    Empty,
    NotObject,
    DuplicateKey,
    TrailingData,
    UnknownField,
    InvalidSyntax,
    SchemaInvalid,
}

struct CliExecution {
    exit_code: u8,
    stdout_json: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FinishStdinPayload {
    claim_receipt: ClaimReceipt,
    decision: ResolutionDecision,
    reason: String,
    evidence: String,
}

#[derive(Serialize)]
struct OriginalTaskCriteriaOutput {
    task_id: TaskId,
    task_spec_json: String,
    input_digest: Digest,
    review_guidance: String,
}

#[derive(Serialize)]
struct UntrustedDeliveryEvidenceOutput {
    untrusted: bool,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    success_candidate: Option<SuccessCandidate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    execution_failure: Option<FailureDetail>,
    #[serde(skip_serializing_if = "Option::is_none")]
    development: Option<pairtern::development::Submission>,
}

#[derive(Serialize)]
struct HandoffCliOutput {
    ok: bool,
    action: &'static str,
    run_id: Option<RunId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    task_id: Option<TaskId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message_id: Option<MessageId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    event_id: Option<EventId>,
    delivery_outcome: &'static str,
    notification_status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    notification_reason_code: Option<SafeReasonCode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    notification_uncertain_reason: Option<UncertainReason>,
    review_status: &'static str,
    ack_status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    verify_ack_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    run_state: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    claim_receipt: Option<ClaimReceipt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowed_decisions: Option<Vec<ResolutionDecision>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    original_task_criteria: Option<OriginalTaskCriteriaOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    untrusted_delivery_evidence: Option<UntrustedDeliveryEvidenceOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resolution_decision: Option<ResolutionDecision>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resolved_at: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    acknowledged_at: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    doctor: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnostic_code: Option<&'static str>,
}

impl HandoffCliOutput {
    fn base(ok: bool, action: &'static str) -> Self {
        Self {
            ok,
            action,
            run_id: None,
            task_id: None,
            message_id: None,
            event_id: None,
            delivery_outcome: UNKNOWN_STATUS,
            notification_status: UNKNOWN_STATUS,
            notification_reason_code: None,
            notification_uncertain_reason: None,
            review_status: UNKNOWN_STATUS,
            ack_status: UNKNOWN_STATUS,
            verify_ack_only: None,
            run_state: None,
            claim_receipt: None,
            allowed_decisions: None,
            original_task_criteria: None,
            untrusted_delivery_evidence: None,
            resolution_decision: None,
            resolved_at: None,
            acknowledged_at: None,
            doctor: None,
            diagnostic_code: None,
        }
    }

    fn error(action: &'static str, diagnostic_code: &'static str) -> Self {
        let mut out = Self::base(false, action);
        out.diagnostic_code = Some(diagnostic_code);
        out
    }

    fn into_execution(self, exit_code: u8) -> CliExecution {
        let stdout_json =
            serde_json::to_string(&self).unwrap_or_else(|_| FALLBACK_ERROR_JSON.to_string());
        CliExecution {
            exit_code,
            stdout_json,
        }
    }
}

pub(crate) fn error_json(action: &'static str, diagnostic_code: &'static str) -> String {
    HandoffCliOutput::error(action, diagnostic_code)
        .into_execution(2)
        .stdout_json
}

fn resolve_handoff_store_root(explicit: Option<&Path>) -> Result<std::path::PathBuf, &'static str> {
    match explicit {
        Some(path) => {
            crate::validate_existing_store_root_path(path, true)?;
            Ok(path.to_path_buf())
        }
        None => env::current_dir().map_err(|_| "cwd_unavailable"),
    }
}

pub(crate) fn handle_handoff(args: &[&str], explicit_store_root: Option<&Path>) -> ExitCode {
    if matches!(args, ["doctor", ..]) {
        if let Some(root) = explicit_store_root
            && crate::validate_existing_store_root_path(root, false).is_err()
        {
            let exec = HandoffCliOutput::error("doctor", "invalid_store_root").into_execution(1);
            println!("{}", exec.stdout_json);
            return ExitCode::from(1);
        }
        #[cfg(windows)]
        {
            match args {
                ["doctor"] => {
                    let (result, details) = pairtern::native::doctor_report();
                    let (mut out, code) = match result {
                        Ok(()) => (HandoffCliOutput::base(true, "doctor"), 0),
                        Err(code) => (HandoffCliOutput::error("doctor", code), 1),
                    };
                    out.doctor = Some(details);
                    println!("{}", out.into_execution(code).stdout_json);
                    return ExitCode::from(code);
                }
                ["doctor", "--print-profile"] => match pairtern::native::print_profile() {
                    Ok(val) => {
                        println!(
                            "{}",
                            serde_json::to_string(&val)
                                .unwrap_or_else(|_| FALLBACK_ERROR_JSON.to_string())
                        );
                        return ExitCode::SUCCESS;
                    }
                    Err(code) => {
                        let exec = HandoffCliOutput::error("doctor", code).into_execution(1);
                        println!("{}", exec.stdout_json);
                        return ExitCode::from(1);
                    }
                },
                _ => {
                    let exec = HandoffCliOutput::error("doctor", "usage_invalid_arguments")
                        .into_execution(2);
                    println!("{}", exec.stdout_json);
                    return ExitCode::from(2);
                }
            }
        }
        #[cfg(not(windows))]
        {
            let exec =
                HandoffCliOutput::error("doctor", "platform_not_supported").into_execution(1);
            println!("{}", exec.stdout_json);
            return ExitCode::from(1);
        }
    }

    let cwd = match env::current_dir() {
        Ok(dir) => dir,
        Err(_) => {
            let exec = HandoffCliOutput::error("handoff", "cwd_unavailable").into_execution(1);
            println!("{}", exec.stdout_json);
            return ExitCode::from(exec.exit_code);
        }
    };
    if matches!(args, ["pack" | "changes", ..]) {
        let store_root = if matches!(args, ["changes", ..]) {
            match resolve_handoff_store_root(explicit_store_root) {
                Ok(dir) => dir,
                Err(code) => {
                    println!("{}", serde_json::json!({"error": code}));
                    return ExitCode::from(1);
                }
            }
        } else {
            cwd.clone()
        };
        return match bundle_io(args, &cwd, &store_root) {
            Ok(text) => {
                println!("{text}");
                ExitCode::SUCCESS
            }
            Err((code, rc)) => {
                println!("{}", serde_json::json!({"error":code}));
                ExitCode::from(rc)
            }
        };
    }
    #[cfg(windows)]
    if args == ["develop"] || args == ["bundle"] {
        let action = if args == ["bundle"] {
            "bundle"
        } else {
            "develop"
        };
        let exec = match read_bounded_stdin(io::stdin())
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
        {
            Some(prompt)
                if !prompt.trim().is_empty()
                    && prompt.len() <= pairtern::development::MAX_PROMPT =>
            {
                let store_root = match resolve_handoff_store_root(explicit_store_root) {
                    Ok(dir) => dir,
                    Err(code) => {
                        let e = HandoffCliOutput::error(action, code).into_execution(1);
                        println!("{}", e.stdout_json);
                        return ExitCode::from(1);
                    }
                };
                let register_known_store = explicit_store_root.is_some();
                let result = if action == "bundle" {
                    let text = prompt.trim_end_matches(['\r', '\n']);
                    pairtern::bundle::verify(&cwd, text).and_then(|_| {
                        pairtern::native::develop_bundle_with_store_registration(
                            &store_root,
                            text,
                            register_known_store,
                        )
                    })
                } else {
                    pairtern::native::develop_with_store_registration(
                        &store_root,
                        &prompt,
                        register_known_store,
                    )
                };
                match result {
                    Ok(report) => start_output(action, Ok(report)),
                    Err(code) => HandoffCliOutput::error(action, code).into_execution(1),
                }
            }
            _ => HandoffCliOutput::error(action, "invalid_prompt").into_execution(2),
        };
        println!("{}", exec.stdout_json);
        return ExitCode::from(exec.exit_code);
    }
    if matches!(args, ["worktree", ..]) {
        if args.len() != 1 {
            let exec =
                HandoffCliOutput::error("worktree", "usage_invalid_arguments").into_execution(2);
            println!("{}", exec.stdout_json);
            return ExitCode::from(exec.exit_code);
        }
        #[cfg(windows)]
        {
            let exec = match read_bounded_stdin(io::stdin()) {
                Ok(bytes) => match pairtern::native::worktree::parse_worktree_request(&bytes) {
                    Ok(req) => match resolve_handoff_store_root(explicit_store_root) {
                        Ok(store_root) => {
                            let register_known_store = explicit_store_root.is_some();
                            match pairtern::native::run_worktree_with_store_registration(
                                &store_root,
                                &req,
                                register_known_store,
                            ) {
                                Ok(report) => start_output("worktree", Ok(report)),
                                Err(code) => {
                                    HandoffCliOutput::error("worktree", code).into_execution(1)
                                }
                            }
                        }
                        Err(code) => HandoffCliOutput::error("worktree", code).into_execution(1),
                    },
                    Err(code) => HandoffCliOutput::error("worktree", code).into_execution(2),
                },
                Err(StdinError::Io) => {
                    HandoffCliOutput::error("worktree", "stdin_io_error").into_execution(1)
                }
                Err(_) => HandoffCliOutput::error("worktree", "invalid_request").into_execution(2),
            };
            println!("{}", exec.stdout_json);
            return ExitCode::from(exec.exit_code);
        }
        #[cfg(not(windows))]
        {
            let exec =
                HandoffCliOutput::error("worktree", "platform_not_supported").into_execution(1);
            println!("{}", exec.stdout_json);
            return ExitCode::from(exec.exit_code);
        }
    }
    let store_root = match resolve_handoff_store_root(explicit_store_root) {
        Ok(dir) => dir,
        Err(code) => {
            let exec = HandoffCliOutput::error("handoff", code).into_execution(1);
            println!("{}", exec.stdout_json);
            return ExitCode::from(1);
        }
    };
    let origin_env = read_origin_env();
    let exec = execute_handoff_with_starter(
        args,
        &store_root,
        origin_env,
        io::stdin(),
        invoke_production_start,
    );
    println!("{}", exec.stdout_json);
    ExitCode::from(exec.exit_code)
}

fn bundle_io(
    args: &[&str],
    repo_cwd: &Path,
    store_root: &Path,
) -> Result<String, (&'static str, u8)> {
    match args {
        ["pack"] => {
            let bytes = read_bounded_stdin(io::stdin()).map_err(|_| ("invalid_plan", 2))?;
            let spec = std::str::from_utf8(&bytes).map_err(|_| ("invalid_plan", 2))?;
            pairtern::bundle::pack(repo_cwd, spec).map_err(|e| (e, 2))
        }
        ["changes", id] => {
            let id = RunId::new(*id).map_err(|_| ("invalid_run", 2))?;
            let c: ClaimReceipt =
                read_and_parse_stdin(io::stdin()).map_err(|(rc, code)| (code, rc))?;
            if c.run_id != id {
                return Err(("claim_receipt_run_id_mismatch", 2));
            }
            let origin = resolve_origin(read_origin_env()).map_err(|e| (e, 1))?;
            let review = load_review_evidence(store_root, origin.context(), &c)
                .map_err(|_| ("unverified_claim", 1))?;
            let UntrustedDeliveryEvidence::Development(dev) = review.untrusted_evidence else {
                return Err(("wrong_task", 1));
            };
            let p = dev.proposal.ok_or(("no_proposal", 1))?;
            let changes =
                pairtern::bundle::changes(repo_cwd, &dev.prompt, &p.text).map_err(|e| (e, 1))?;
            Ok(serde_json::json!({"run_id":id,"untrusted":true,"changes":changes}).to_string())
        }
        _ => Err(("usage_invalid_arguments", 2)),
    }
}

fn read_origin_env() -> OriginEnv {
    match env::var_os("CODEX_THREAD_ID") {
        None => OriginEnv::Missing,
        Some(raw) => match raw.into_string() {
            Ok(text) => OriginEnv::Value(text),
            Err(_) => OriginEnv::NonUtf8,
        },
    }
}

#[cfg(windows)]
fn invoke_production_start(
    base_path: &Path,
    _origin: &OriginBinding,
    options: HandoffStartOptions,
) -> Result<HandoffStartReport, StartDispatchError> {
    pairtern::native::start(base_path, options).map_err(StartDispatchError::Start)
}

#[cfg(not(windows))]
fn invoke_production_start(
    _base_path: &Path,
    _origin: &OriginBinding,
    _options: HandoffStartOptions,
) -> Result<HandoffStartReport, StartDispatchError> {
    Err(StartDispatchError::PlatformUnsupported)
}

fn execute_handoff_with_starter<R, S>(
    args: &[&str],
    base_path: &Path,
    origin_env: OriginEnv,
    stdin: R,
    starter: S,
) -> CliExecution
where
    R: Read,
    S: FnOnce(
        &Path,
        &OriginBinding,
        HandoffStartOptions,
    ) -> Result<HandoffStartReport, StartDispatchError>,
{
    let parsed = match parse_handoff_args(args) {
        Ok(action) => action,
        Err((action_name, code)) => {
            return HandoffCliOutput::error(action_name, code).into_execution(2);
        }
    };

    match parsed {
        ParsedHandoffAction::Start(scenario) => {
            let origin = match resolve_origin(origin_env) {
                Ok(binding) => binding,
                Err(code) => return HandoffCliOutput::error("start", code).into_execution(1),
            };
            run_start(base_path, &origin, scenario, starter)
        }
        ParsedHandoffAction::Inspect(run_id) => {
            let origin = match resolve_origin(origin_env) {
                Ok(binding) => binding,
                Err(code) => return HandoffCliOutput::error("inspect", code).into_execution(1),
            };
            run_inspect(base_path, &origin, &run_id)
        }
        ParsedHandoffAction::Claim(run_id) => {
            let origin = match resolve_origin(origin_env) {
                Ok(binding) => binding,
                Err(code) => return HandoffCliOutput::error("claim", code).into_execution(1),
            };
            run_claim(base_path, &origin, &run_id)
        }
        ParsedHandoffAction::Evidence(run_id) => {
            let claim_receipt: ClaimReceipt = match read_and_parse_stdin(stdin) {
                Ok(receipt) => receipt,
                Err((exit_code, code)) => {
                    return HandoffCliOutput::error("evidence", code).into_execution(exit_code);
                }
            };
            if claim_receipt.run_id != run_id {
                return HandoffCliOutput::error("evidence", "claim_receipt_run_id_mismatch")
                    .into_execution(2);
            }
            let origin = match resolve_origin(origin_env) {
                Ok(binding) => binding,
                Err(code) => return HandoffCliOutput::error("evidence", code).into_execution(1),
            };
            run_evidence(base_path, &origin, &claim_receipt)
        }
        ParsedHandoffAction::Finish(run_id) => {
            let payload: FinishStdinPayload = match read_and_parse_stdin(stdin) {
                Ok(parsed_payload) => parsed_payload,
                Err((exit_code, code)) => {
                    return HandoffCliOutput::error("finish", code).into_execution(exit_code);
                }
            };
            if payload.claim_receipt.run_id != run_id {
                return HandoffCliOutput::error("finish", "claim_receipt_run_id_mismatch")
                    .into_execution(2);
            }
            if payload.reason.trim().is_empty() || payload.evidence.trim().is_empty() {
                return HandoffCliOutput::error("finish", "stdin_blank_review_text")
                    .into_execution(2);
            }
            let reason = match NonEmptyText::new(payload.reason.as_str()) {
                Ok(val) => val,
                Err(_) => {
                    return HandoffCliOutput::error("finish", "stdin_invalid_review_text")
                        .into_execution(2);
                }
            };
            let evidence = match NonEmptyText::new(payload.evidence.as_str()) {
                Ok(val) => val,
                Err(_) => {
                    return HandoffCliOutput::error("finish", "stdin_invalid_review_text")
                        .into_execution(2);
                }
            };
            let origin = match resolve_origin(origin_env) {
                Ok(binding) => binding,
                Err(code) => return HandoffCliOutput::error("finish", code).into_execution(1),
            };
            let submission = ExternalReviewSubmission {
                claim_receipt: payload.claim_receipt,
                decision: payload.decision,
                reason,
                evidence,
            };
            run_finish(base_path, &origin, submission)
        }
    }
}

fn parse_handoff_args(args: &[&str]) -> Result<ParsedHandoffAction, (&'static str, &'static str)> {
    match args {
        [] => Err(("handoff", "usage_missing_subcommand")),
        ["start", raw_scenario] => match SimulationScenario::parse(raw_scenario) {
            Some(scenario) => Ok(ParsedHandoffAction::Start(scenario)),
            None => Err(("start", "usage_invalid_scenario")),
        },
        ["start", ..] => Err(("start", "usage_invalid_arguments")),
        ["inspect", raw_run_id] => {
            parse_run_id_arg("inspect", raw_run_id).map(ParsedHandoffAction::Inspect)
        }
        ["inspect", ..] => Err(("inspect", "usage_invalid_arguments")),
        ["claim", raw_run_id] => {
            parse_run_id_arg("claim", raw_run_id).map(ParsedHandoffAction::Claim)
        }
        ["claim", ..] => Err(("claim", "usage_invalid_arguments")),
        ["evidence", raw_run_id] => {
            parse_run_id_arg("evidence", raw_run_id).map(ParsedHandoffAction::Evidence)
        }
        ["evidence", ..] => Err(("evidence", "usage_invalid_arguments")),
        ["finish", raw_run_id] => {
            parse_run_id_arg("finish", raw_run_id).map(ParsedHandoffAction::Finish)
        }
        ["finish", ..] => Err(("finish", "usage_invalid_arguments")),
        [_, ..] => Err(("handoff", "usage_unknown_subcommand")),
    }
}

fn parse_run_id_arg(
    action: &'static str,
    raw_run_id: &str,
) -> Result<RunId, (&'static str, &'static str)> {
    RunId::new(raw_run_id).map_err(|_| (action, "usage_invalid_run_id"))
}

fn resolve_origin(origin_env: OriginEnv) -> Result<OriginBinding, &'static str> {
    match origin_env {
        OriginEnv::Missing => OriginBinding::resolve(None).map_err(map_host_error),
        OriginEnv::NonUtf8 => Err("origin_invalid"),
        OriginEnv::Value(raw) => OriginBinding::resolve(Some(raw.as_str())).map_err(map_host_error),
    }
}

fn run_start<S>(
    base_path: &Path,
    origin: &OriginBinding,
    scenario: SimulationScenario,
    starter: S,
) -> CliExecution
where
    S: FnOnce(
        &Path,
        &OriginBinding,
        HandoffStartOptions,
    ) -> Result<HandoffStartReport, StartDispatchError>,
{
    start_output(
        "start",
        starter(base_path, origin, HandoffStartOptions::new(scenario)),
    )
}
fn start_output(
    action: &'static str,
    result: Result<HandoffStartReport, StartDispatchError>,
) -> CliExecution {
    match result {
        Ok(report) => {
            let accepted = report.notification_accepted();
            let succeeded = accepted
                && (!matches!(action, "develop" | "bundle" | "worktree")
                    || report.delivery_outcome == DeliveryOutcome::Success);
            let mut out = HandoffCliOutput::base(succeeded, action);
            out.run_id = Some(report.run_id);
            out.task_id = Some(report.task_id);
            out.message_id = Some(report.message_id);
            out.event_id = Some(report.intent.event_id);
            out.delivery_outcome = delivery_outcome_str(report.delivery_outcome);
            apply_notification_state(&mut out, &report.receipt);
            apply_run_status(&mut out, &report.status);
            if !accepted {
                out.diagnostic_code = Some(notification_not_accepted_code(&report.receipt));
            }
            if accepted && !succeeded {
                out.diagnostic_code = Some("worker_failed");
            }
            out.into_execution(if succeeded { 0 } else { 1 })
        }
        Err(err) => map_start_error(err).into_execution(1),
    }
}

fn run_inspect(base_path: &Path, origin: &OriginBinding, run_id: &RunId) -> CliExecution {
    match inspect_handoff_notification(base_path, origin.context(), run_id) {
        Ok(inspection) => {
            let mut out = HandoffCliOutput::base(true, "inspect");
            out.run_id = Some(inspection.intent.run_id);
            out.task_id = Some(inspection.intent.task_id);
            out.message_id = Some(inspection.intent.message_id);
            out.event_id = Some(inspection.intent.event_id);
            out.delivery_outcome = inspection
                .status
                .delivery_outcome
                .map_or(UNKNOWN_STATUS, delivery_outcome_str);
            apply_notification_state(&mut out, &inspection.receipt);
            apply_run_status(&mut out, &inspection.status);
            out.into_execution(0)
        }
        Err(err) => map_handoff_error("inspect", err).into_execution(1),
    }
}

fn run_claim(base_path: &Path, origin: &OriginBinding, run_id: &RunId) -> CliExecution {
    match claim_handoff(base_path, origin.context(), run_id) {
        Ok(grant) => {
            let mut out = HandoffCliOutput::base(true, "claim");
            out.run_id = Some(grant.claim.run_id);
            out.task_id = Some(grant.claim.task_id);
            out.message_id = Some(grant.claim.message_id);
            out.event_id = Some(grant.claim_receipt.event_id.clone());
            out.delivery_outcome = delivery_outcome_str(grant.claim.delivery_outcome);
            apply_notification_state(&mut out, &grant.notification_receipt);
            apply_run_status(&mut out, &grant.status);
            out.claim_receipt = Some(grant.claim_receipt);
            out.into_execution(0)
        }
        Err(err) => map_handoff_error("claim", err).into_execution(1),
    }
}

fn run_evidence(
    base_path: &Path,
    origin: &OriginBinding,
    claim_receipt: &ClaimReceipt,
) -> CliExecution {
    match load_review_evidence(base_path, origin.context(), claim_receipt) {
        Ok(bundle) => {
            let mut out = HandoffCliOutput::base(true, "evidence");
            out.run_id = Some(bundle.run_id);
            out.task_id = Some(bundle.task_id);
            out.message_id = Some(bundle.message_id);
            out.event_id = Some(bundle.event_id);
            out.delivery_outcome = delivery_outcome_str(bundle.delivery_outcome);
            apply_notification_state(&mut out, &bundle.notification_receipt);
            apply_run_status(&mut out, &bundle.status);
            out.allowed_decisions = Some(bundle.allowed_decisions);
            out.original_task_criteria = Some(OriginalTaskCriteriaOutput {
                task_id: bundle.original_task_criteria.task_id,
                task_spec_json: bundle.original_task_criteria.task_spec_json,
                input_digest: bundle.original_task_criteria.input_digest,
                review_guidance: bundle.original_task_criteria.review_guidance,
            });
            out.untrusted_delivery_evidence = Some(match bundle.untrusted_evidence {
                UntrustedDeliveryEvidence::Development(dev) => UntrustedDeliveryEvidenceOutput {
                    untrusted: true,
                    kind: "development",
                    development: Some(dev),
                    success_candidate: None,
                    execution_failure: None,
                },
                UntrustedDeliveryEvidence::SuccessCandidate(candidate) => {
                    UntrustedDeliveryEvidenceOutput {
                        untrusted: true,
                        kind: "success_candidate",
                        success_candidate: Some(candidate),
                        development: None,
                        execution_failure: None,
                    }
                }
                UntrustedDeliveryEvidence::ExecutionFailure(detail) => {
                    UntrustedDeliveryEvidenceOutput {
                        untrusted: true,
                        kind: "execution_failure",
                        success_candidate: None,
                        development: None,
                        execution_failure: Some(detail),
                    }
                }
            });
            out.into_execution(0)
        }
        Err(err) => map_handoff_error("evidence", err).into_execution(1),
    }
}

fn run_finish(
    base_path: &Path,
    origin: &OriginBinding,
    submission: ExternalReviewSubmission,
) -> CliExecution {
    match finish_handoff(base_path, origin.context(), submission) {
        Ok(report) => {
            let mut out = HandoffCliOutput::base(true, "finish");
            out.run_id = Some(report.run_id);
            out.task_id = Some(report.task_id);
            out.message_id = Some(report.message_id);
            out.event_id = Some(report.event_id);
            out.delivery_outcome = delivery_outcome_str(report.delivery_outcome);
            // Finish report does not carry notification receipt state; keep unknown.
            out.notification_status = UNKNOWN_STATUS;
            apply_run_status(&mut out, &report.status);
            out.review_status = resolution_decision_str(report.resolution.decision);
            out.ack_status = "recorded";
            out.resolution_decision = Some(report.resolution.decision);
            out.resolved_at = Some(report.resolution.resolved_at);
            out.acknowledged_at = Some(report.ack.acknowledged_at);
            out.into_execution(0)
        }
        Err(err) => map_handoff_error("finish", err).into_execution(1),
    }
}

fn apply_notification_state(out: &mut HandoffCliOutput, receipt: &NotificationReceiptState) {
    match receipt {
        NotificationReceiptState::Recorded(record) => {
            out.notification_status = record.status.as_str();
            out.notification_reason_code = Some(record.reason_code.clone());
            out.notification_uncertain_reason = record.uncertain_reason;
        }
        NotificationReceiptState::MissingUnknown => {
            out.notification_status = UNKNOWN_STATUS;
            out.notification_reason_code = None;
            out.notification_uncertain_reason = None;
        }
    }
}

fn apply_run_status(out: &mut HandoffCliOutput, status: &RunStatus) {
    out.run_state = Some(run_state_str(status.state));
    out.review_status = review_status_from_run_status(status);
    out.ack_status = ack_status_from_run_status(status);
    if status.verify_ack_only || status.state == RunState::AckPending {
        out.verify_ack_only = Some(true);
    }
    if let Some(decision) = status.resolution_decision {
        out.resolution_decision = Some(decision);
    }
    if let Some(resolved_at) = &status.resolved_at {
        out.resolved_at = Some(resolved_at.clone());
    }
    if let Some(ack_at) = &status.acknowledged_at {
        out.acknowledged_at = Some(ack_at.clone());
    }
}

fn delivery_outcome_str(outcome: DeliveryOutcome) -> &'static str {
    match outcome {
        DeliveryOutcome::Success => "success",
        DeliveryOutcome::Failure => "failure",
    }
}

fn resolution_decision_str(decision: ResolutionDecision) -> &'static str {
    match decision {
        ResolutionDecision::Accepted => "accepted",
        ResolutionDecision::Rejected => "rejected",
        ResolutionDecision::FailureExplained => "failure_explained",
    }
}

fn run_state_str(state: RunState) -> &'static str {
    match state {
        RunState::Created => "created",
        RunState::AwaitingReview => "awaiting_review",
        RunState::AwaitingExplanation => "awaiting_explanation",
        RunState::ReviewClaimed => "review_claimed",
        RunState::ExplanationClaimed => "explanation_claimed",
        RunState::AckPending => "ack_pending",
        RunState::Completed => "completed",
        RunState::Inconsistent => "inconsistent",
    }
}

fn review_status_from_run_status(status: &RunStatus) -> &'static str {
    match status.state {
        RunState::Created => "not_started",
        RunState::AwaitingReview => "awaiting_review",
        RunState::AwaitingExplanation => "awaiting_explanation",
        RunState::ReviewClaimed => "review_claimed",
        RunState::ExplanationClaimed => "explanation_claimed",
        RunState::AckPending | RunState::Completed => status
            .resolution_decision
            .map_or("resolved", resolution_decision_str),
        RunState::Inconsistent => "inconsistent",
    }
}

fn ack_status_from_run_status(status: &RunStatus) -> &'static str {
    match status.state {
        RunState::Completed => "recorded",
        RunState::AckPending => "pending_verify_only",
        RunState::Created
        | RunState::AwaitingReview
        | RunState::AwaitingExplanation
        | RunState::ReviewClaimed
        | RunState::ExplanationClaimed => "not_recorded",
        RunState::Inconsistent => "inconsistent",
    }
}

fn notification_not_accepted_code(receipt: &NotificationReceiptState) -> &'static str {
    match receipt {
        NotificationReceiptState::Recorded(record) => match record.status {
            NotificationReceiptStatus::Rejected => "notification_rejected",
            NotificationReceiptStatus::Uncertain => "notification_uncertain",
            NotificationReceiptStatus::Accepted => "notification_not_accepted",
        },
        NotificationReceiptState::MissingUnknown => "notification_status_unknown",
    }
}

fn map_host_error(err: HostError) -> &'static str {
    match err {
        HostError::MissingSessionUuid => "origin_missing",
        _ => "origin_invalid",
    }
}

fn map_start_error(err: StartDispatchError) -> HandoffCliOutput {
    match err {
        #[cfg(any(not(windows), test))]
        StartDispatchError::PlatformUnsupported => {
            HandoffCliOutput::error("start", "platform_not_supported")
        }
        StartDispatchError::Start(start_err) => match start_err {
            StartError::Origin(host_err) => {
                HandoffCliOutput::error("start", map_host_error(host_err))
            }
            StartError::Preflight => HandoffCliOutput::error("start", "start_preflight_blocked"),
            StartError::Core(handoff_err) => map_handoff_error("start", handoff_err),
            StartError::Integrity(run_id) => {
                let mut out = HandoffCliOutput::error("start", "start_integrity_error");
                out.run_id = Some(run_id);
                out
            }
        },
    }
}

fn map_handoff_error(action: &'static str, err: HandoffError) -> HandoffCliOutput {
    match err {
        HandoffError::Host(host_err) => HandoffCliOutput::error(action, map_host_error(host_err)),
        HandoffError::Protocol(ProtocolError::AlreadyClaimed { .. }) => {
            HandoffCliOutput::error(action, "already_claimed")
        }
        HandoffError::Protocol(_) => HandoffCliOutput::error(action, "protocol_error"),
        HandoffError::Simulation(_) => HandoffCliOutput::error(action, "simulation_error"),
        HandoffError::Notification(_) => HandoffCliOutput::error(action, "notification_error"),
        HandoffError::WrongOriginThread { .. } | HandoffError::WrongOriginSessionUuid { .. } => {
            HandoffCliOutput::error(action, "wrong_origin")
        }
        HandoffError::SimulatedOriginNotAllowed => {
            HandoffCliOutput::error(action, "origin_simulated_not_allowed")
        }
        HandoffError::MissingHandoffIntent { .. } => {
            HandoffCliOutput::error(action, "missing_handoff_intent")
        }
        HandoffError::ClaimReceiptMismatch { .. } => {
            HandoffCliOutput::error(action, "claim_receipt_mismatch")
        }
        HandoffError::InvalidDecisionForOutcome { .. } => {
            HandoffCliOutput::error(action, "invalid_decision_for_outcome")
        }
        HandoffError::AlreadyResolved { state, .. } => match state {
            RunState::AckPending => {
                let mut res = HandoffCliOutput::error(action, "ack_pending_verify_only");
                res.review_status = "resolved";
                res.ack_status = "pending_verify_only";
                res.verify_ack_only = Some(true);
                res.run_state = Some("ack_pending");
                res
            }
            RunState::Completed => {
                let mut res = HandoffCliOutput::error(action, "already_completed");
                res.review_status = "resolved";
                res.ack_status = "recorded";
                res.run_state = Some("completed");
                res
            }
            other => {
                let mut res = HandoffCliOutput::error(action, "already_resolved");
                res.run_state = Some(run_state_str(other));
                res
            }
        },
        HandoffError::InvalidRunState { actual, .. } => {
            let mut res = HandoffCliOutput::error(action, "invalid_run_state");
            res.run_state = Some(run_state_str(actual));
            if actual == RunState::Inconsistent {
                res.review_status = "inconsistent";
                res.ack_status = "inconsistent";
            }
            res
        }
        HandoffError::RecordVerificationFailed { .. } => {
            HandoffCliOutput::error(action, "record_verification_failed")
        }
        HandoffError::UnsafePath { .. } => HandoffCliOutput::error(action, "unsafe_path"),
    }
}

fn read_and_parse_stdin<R: Read, T: DeserializeOwned>(reader: R) -> Result<T, (u8, &'static str)> {
    let bytes = read_bounded_stdin(reader).map_err(map_stdin_error)?;
    parse_strict_stdin_json(&bytes).map_err(map_stdin_error)
}

fn read_bounded_stdin<R: Read>(reader: R) -> Result<Vec<u8>, StdinError> {
    let mut buf = Vec::new();
    let limit = (MAX_STDIN_BYTES as u64) + 1;
    reader
        .take(limit)
        .read_to_end(&mut buf)
        .map_err(|_| StdinError::Io)?;
    if buf.len() > MAX_STDIN_BYTES {
        return Err(StdinError::TooLarge);
    }
    Ok(buf)
}

fn parse_strict_stdin_json<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, StdinError> {
    let text = std::str::from_utf8(bytes).map_err(|_| StdinError::InvalidUtf8)?;
    let trimmed = text.trim_start_matches([' ', '\t', '\r', '\n']);
    if trimmed.is_empty() {
        return Err(StdinError::Empty);
    }
    if !trimmed.starts_with('{') {
        return Err(StdinError::NotObject);
    }

    let mut key_check_de = serde_json::Deserializer::from_str(text);
    NoDupKeysSeed
        .deserialize(&mut key_check_de)
        .map_err(classify_json_error)?;
    key_check_de.end().map_err(|_| StdinError::TrailingData)?;

    let mut value_de = serde_json::Deserializer::from_str(text);
    let value = T::deserialize(&mut value_de).map_err(classify_json_error)?;
    value_de.end().map_err(|_| StdinError::TrailingData)?;
    Ok(value)
}

fn classify_json_error(err: serde_json::Error) -> StdinError {
    match err.classify() {
        serde_json::error::Category::Data => {
            let msg = err.to_string();
            if msg.contains(DUP_KEY_MARKER) || msg.starts_with("duplicate field ") {
                StdinError::DuplicateKey
            } else if msg.starts_with("unknown field ") {
                StdinError::UnknownField
            } else {
                StdinError::SchemaInvalid
            }
        }
        serde_json::error::Category::Syntax | serde_json::error::Category::Eof => {
            StdinError::InvalidSyntax
        }
        serde_json::error::Category::Io => StdinError::Io,
    }
}

fn map_stdin_error(err: StdinError) -> (u8, &'static str) {
    match err {
        StdinError::Io => (1, "stdin_io_error"),
        StdinError::TooLarge => (2, "stdin_too_large"),
        StdinError::InvalidUtf8 => (2, "stdin_invalid_utf8"),
        StdinError::Empty => (2, "stdin_empty"),
        StdinError::NotObject => (2, "stdin_not_object"),
        StdinError::DuplicateKey => (2, "stdin_duplicate_key"),
        StdinError::TrailingData => (2, "stdin_trailing_data"),
        StdinError::UnknownField => (2, "stdin_unknown_field"),
        StdinError::InvalidSyntax => (2, "stdin_invalid_json"),
        StdinError::SchemaInvalid => (2, "stdin_schema_invalid"),
    }
}

struct NoDupKeysSeed;

impl<'de> DeserializeSeed<'de> for NoDupKeysSeed {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(NoDupKeysVisitor)
    }
}

struct NoDupKeysVisitor;

impl<'de> Visitor<'de> for NoDupKeysVisitor {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value without duplicate object keys")
    }

    fn visit_bool<E>(self, _v: bool) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_i64<E>(self, _v: i64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_u64<E>(self, _v: u64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_f64<E>(self, _v: f64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_str<E>(self, _v: &str) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(())
    }

    // Neither input schema permits arrays. The default visitor rejects positional structs.
    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut seen = BTreeSet::<String>::new();
        while let Some(key) = map.next_key::<String>()? {
            if !seen.insert(key) {
                return Err(de::Error::custom(DUP_KEY_MARKER));
            }
            map.next_value_seed(NoDupKeysSeed)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use pairtern::trusted::{TransportObservation, start_with_transport};
    use pairtern::{
        ACK_FILE, ARTIFACT_FILE, ARTIFACTS_DIR_NAME, DELIVERY_FILE, RUN_FILE, RUNS_DIR_NAME,
        RecordResolutionInput, STORE_DIR_NAME, SimulationClock, UtcClock, intent_path,
        receipt_path, record_resolution,
    };
    use serde_json::{Value, json};

    const ORIGIN_A: &str = "11111111-2222-4333-8444-555555555555";
    const ORIGIN_B: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

    struct ScopedTempDir(PathBuf);

    impl ScopedTempDir {
        fn new(label: &str) -> Self {
            let pid = std::process::id();
            let base = env::temp_dir();
            for _ in 0..256 {
                let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
                let candidate = base.join(format!("pairtern-handoff-cli-{label}-{pid}-{seq}"));
                if fs::create_dir(&candidate).is_ok() {
                    return Self(candidate);
                }
            }
            panic!("failed to create unique temporary directory for handoff_cli tests");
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

    fn parse_single_json(exec: &CliExecution) -> Value {
        let mut de = serde_json::Deserializer::from_str(&exec.stdout_json);
        let val = Value::deserialize(&mut de).expect("stdout must be valid JSON");
        de.end()
            .expect("stdout must contain exactly one JSON value");
        assert!(val.is_object(), "stdout JSON must be a single object");
        assert!(val.get("delivery_outcome").is_some());
        assert!(val.get("notification_status").is_some());
        assert!(val.get("review_status").is_some());
        assert!(val.get("ack_status").is_some());
        val
    }

    fn run_with_observation(
        args: &[&str],
        base: &Path,
        origin: OriginEnv,
        stdin_bytes: &[u8],
        observation: TransportObservation,
        calls: Arc<AtomicUsize>,
    ) -> (CliExecution, Value) {
        let exec = execute_handoff_with_starter(
            args,
            base,
            origin,
            stdin_bytes,
            move |base_path, binding, options| {
                let calls_inner = Arc::clone(&calls);
                start_with_transport(base_path, binding, options, move |req| {
                    calls_inner.fetch_add(1, Ordering::SeqCst);
                    let _argv = req.arguments();
                    observation
                })
                .map_err(StartDispatchError::Start)
            },
        );
        let json = parse_single_json(&exec);
        (exec, json)
    }

    fn run_cli_no_start(
        args: &[&str],
        base: &Path,
        origin: OriginEnv,
        stdin_bytes: &[u8],
    ) -> (CliExecution, Value) {
        let exec = execute_handoff_with_starter(
            args,
            base,
            origin,
            stdin_bytes,
            |_base_path, _binding, _options| Err(StartDispatchError::Start(StartError::Preflight)),
        );
        let json = parse_single_json(&exec);
        (exec, json)
    }

    fn assert_no_sensitive_leak(output: &str, forbidden_fragments: &[&str]) {
        let lower = output.to_ascii_lowercase();
        for fragment in forbidden_fragments {
            assert!(
                !lower.contains(&fragment.to_ascii_lowercase()),
                "unexpected sensitive or forbidden fragment '{fragment}' in output: {output}"
            );
        }
    }

    #[test]
    fn cli_rejects_invalid_args_and_run_id_with_exit_2_and_zero_writes() {
        let dir = ScopedTempDir::new("invalid-args");
        let secret_marker = "secret-invalid-arg-marker-999";
        let cases: Vec<Vec<&str>> = vec![
            vec![],
            vec!["unknown-sub"],
            vec!["start"],
            vec!["start", secret_marker],
            vec!["start", "correct", "extra"],
            vec!["inspect"],
            vec!["inspect", "../bad-run"],
            vec!["inspect", "run-001", "extra"],
            vec!["claim"],
            vec!["claim", "BAD_UPPER"],
            vec!["evidence", "run-001", "extra"],
            vec!["finish", "BAD_UPPER/invalid"],
            vec!["finish", secret_marker],
        ];

        for args in cases {
            let (exec, json) = run_cli_no_start(&args, dir.path(), OriginEnv::Missing, b"");
            assert_eq!(exec.exit_code, 2, "expected exit 2 for args {args:?}");
            assert_eq!(json["ok"], false);
            assert_eq!(json["delivery_outcome"], "unknown");
            assert_eq!(json["notification_status"], "unknown");
            assert_eq!(json["review_status"], "unknown");
            assert_eq!(json["ack_status"], "unknown");
            assert!(json["diagnostic_code"].as_str().is_some());
            assert_no_sensitive_leak(
                &exec.stdout_json,
                &[secret_marker, "../bad-run", "BAD_UPPER"],
            );
        }
        assert!(
            !dir.path().join(STORE_DIR_NAME).exists(),
            "invalid usage must cause zero writes"
        );
    }

    #[test]
    fn cli_rejects_missing_invalid_and_wrong_origin_context() {
        let dir = ScopedTempDir::new("origin-errors");
        let bad_env = "not-a-valid-uuid-secret-token";

        let (exec_missing, json_missing) =
            run_cli_no_start(&["start", "correct"], dir.path(), OriginEnv::Missing, b"");
        assert_eq!(exec_missing.exit_code, 1);
        assert_eq!(json_missing["diagnostic_code"], "origin_missing");

        let (exec_non_utf8, json_non_utf8) =
            run_cli_no_start(&["start", "correct"], dir.path(), OriginEnv::NonUtf8, b"");
        assert_eq!(exec_non_utf8.exit_code, 1);
        assert_eq!(json_non_utf8["diagnostic_code"], "origin_invalid");

        let (exec_bad, json_bad) = run_cli_no_start(
            &["start", "correct"],
            dir.path(),
            OriginEnv::Value(bad_env.to_string()),
            b"",
        );
        assert_eq!(exec_bad.exit_code, 1);
        assert_eq!(json_bad["diagnostic_code"], "origin_invalid");
        assert_no_sensitive_leak(&exec_bad.stdout_json, &[bad_env]);
        assert!(!dir.path().join(STORE_DIR_NAME).exists());

        // Start a run under ORIGIN_A, then verify ORIGIN_B is rejected on inspect/claim/evidence/finish.
        let calls = Arc::new(AtomicUsize::new(0));
        let (start_exec, start_json) = run_with_observation(
            &["start", "correct"],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            b"",
            TransportObservation::CleanExit,
            Arc::clone(&calls),
        );
        assert_eq!(start_exec.exit_code, 0);
        let run_id = start_json["run_id"].as_str().expect("run_id").to_string();

        let (insp_b, insp_b_json) = run_cli_no_start(
            &["inspect", &run_id],
            dir.path(),
            OriginEnv::Value(ORIGIN_B.to_string()),
            b"",
        );
        assert_eq!(insp_b.exit_code, 1);
        assert_eq!(insp_b_json["diagnostic_code"], "wrong_origin");

        let (claim_b, claim_b_json) = run_cli_no_start(
            &["claim", &run_id],
            dir.path(),
            OriginEnv::Value(ORIGIN_B.to_string()),
            b"",
        );
        assert_eq!(claim_b.exit_code, 1);
        assert_eq!(claim_b_json["diagnostic_code"], "wrong_origin");
        assert!(claim_b_json.get("claim_receipt").is_none());

        // Claim under ORIGIN_A, then ensure ORIGIN_B cannot read evidence or finish even with the receipt.
        let (claim_a, claim_a_json) = run_cli_no_start(
            &["claim", &run_id],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            b"",
        );
        assert_eq!(claim_a.exit_code, 0);
        let receipt_str = serde_json::to_string(&claim_a_json["claim_receipt"]).unwrap();

        let (ev_b, ev_b_json) = run_cli_no_start(
            &["evidence", &run_id],
            dir.path(),
            OriginEnv::Value(ORIGIN_B.to_string()),
            receipt_str.as_bytes(),
        );
        assert_eq!(ev_b.exit_code, 1);
        assert_eq!(ev_b_json["diagnostic_code"], "wrong_origin");

        let finish_payload = json!({
            "claim_receipt": claim_a_json["claim_receipt"],
            "decision": "accepted",
            "reason": "Verified independently.",
            "evidence": "Checked all five years."
        })
        .to_string();
        let (fin_b, fin_b_json) = run_cli_no_start(
            &["finish", &run_id],
            dir.path(),
            OriginEnv::Value(ORIGIN_B.to_string()),
            finish_payload.as_bytes(),
        );
        assert_eq!(fin_b.exit_code, 1);
        assert_eq!(fin_b_json["diagnostic_code"], "wrong_origin");
    }

    #[test]
    fn cli_start_preflight_policy_denial_exits_1_with_zero_writes_and_no_leak() {
        let dir = ScopedTempDir::new("preflight-denied");
        let (exec, json) = run_cli_no_start(
            &["start", "correct"],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            b"",
        );
        assert_eq!(exec.exit_code, 1);
        assert_eq!(json["ok"], false);
        assert_eq!(json["action"], "start");
        assert!(json["run_id"].is_null());
        assert_eq!(json["delivery_outcome"], "unknown");
        assert_eq!(json["notification_status"], "unknown");
        assert_eq!(json["review_status"], "unknown");
        assert_eq!(json["ack_status"], "unknown");
        assert_eq!(json["diagnostic_code"], "start_preflight_blocked");
        assert!(
            !dir.path().join(STORE_DIR_NAME).exists(),
            "preflight policy denial must write zero run files"
        );
        assert_no_sensitive_leak(
            &exec.stdout_json,
            &[
                ".exe",
                "c:\\",
                "/usr/",
                "retry",
                "resend",
                &dir.path().display().to_string(),
            ],
        );

        // Verify non-Windows rejection path as well.
        let platform_exec = execute_handoff_with_starter(
            &["start", "correct"],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            &b""[..],
            |_base, _origin, _opts| Err(StartDispatchError::PlatformUnsupported),
        );
        let platform_json = parse_single_json(&platform_exec);
        assert_eq!(platform_exec.exit_code, 1);
        assert_eq!(platform_json["diagnostic_code"], "platform_not_supported");
        assert!(!dir.path().join(STORE_DIR_NAME).exists());
    }

    #[test]
    fn cli_start_launch_blocked_preserves_delivery_and_inspect_twice_is_idempotent() {
        let dir = ScopedTempDir::new("launch-blocked-drift");
        let calls = Arc::new(AtomicUsize::new(0));

        let (start_exec, start_json) = run_with_observation(
            &["start", "correct"],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            b"",
            TransportObservation::LaunchBlocked,
            Arc::clone(&calls),
        );
        assert_eq!(start_exec.exit_code, 1);
        assert_eq!(start_json["ok"], false);
        assert_eq!(start_json["action"], "start");
        let run_id_str = start_json["run_id"]
            .as_str()
            .expect("run_id must be preserved on LaunchBlocked")
            .to_string();
        let run_id = RunId::new(&run_id_str).expect("valid preserved run_id");
        assert_eq!(start_json["delivery_outcome"], "success");
        assert_eq!(start_json["notification_status"], "rejected");
        assert_eq!(start_json["notification_reason_code"], "launch_blocked");
        assert_eq!(start_json["review_status"], "awaiting_review");
        assert_eq!(start_json["ack_status"], "not_recorded");
        assert_eq!(start_json["diagnostic_code"], "notification_rejected");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        assert_no_sensitive_leak(
            &start_exec.stdout_json,
            &[
                ".exe",
                "c:\\",
                "retry",
                "resend",
                "try again",
                "re-run",
                &dir.path().display().to_string(),
            ],
        );

        // Confirm delivery and rejected receipt records are persisted.
        let run_dir = dir
            .path()
            .join(STORE_DIR_NAME)
            .join(RUNS_DIR_NAME)
            .join(run_id.as_str());
        let artifact_file = dir
            .path()
            .join(STORE_DIR_NAME)
            .join(ARTIFACTS_DIR_NAME)
            .join(run_id.as_str())
            .join(ARTIFACT_FILE);
        assert!(run_dir.join(RUN_FILE).is_file());
        assert!(run_dir.join(DELIVERY_FILE).is_file());
        assert!(artifact_file.is_file());
        assert!(intent_path(dir.path(), &run_id).is_file());
        let receipt_file = receipt_path(dir.path(), &run_id);
        assert!(receipt_file.is_file());
        let receipt_bytes_before = fs::read(&receipt_file).expect("read receipt.json bytes");

        // Inspect twice and assert zero extra transport calls and byte-identical receipt.
        for _ in 0..2 {
            let (insp_exec, insp_json) = run_with_observation(
                &["inspect", &run_id_str],
                dir.path(),
                OriginEnv::Value(ORIGIN_A.to_string()),
                b"",
                TransportObservation::LaunchBlocked,
                Arc::clone(&calls),
            );
            assert_eq!(insp_exec.exit_code, 0);
            assert_eq!(insp_json["ok"], true);
            assert_eq!(insp_json["run_id"], run_id_str);
            assert_eq!(insp_json["delivery_outcome"], "success");
            assert_eq!(insp_json["notification_status"], "rejected");
            assert_eq!(insp_json["notification_reason_code"], "launch_blocked");
            assert_eq!(insp_json["review_status"], "awaiting_review");
            assert_eq!(insp_json["ack_status"], "not_recorded");
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            let receipt_bytes_after = fs::read(&receipt_file).expect("read receipt.json bytes");
            assert_eq!(receipt_bytes_before, receipt_bytes_after);
            assert_no_sensitive_leak(
                &insp_exec.stdout_json,
                &[
                    ".exe",
                    "c:\\",
                    "retry",
                    "resend",
                    "try again",
                    "re-run",
                    &dir.path().display().to_string(),
                ],
            );
        }
    }

    #[test]
    fn cli_full_handoff_correct_accepted_and_flawed_rejected_archive_cleanly() {
        let dir = ScopedTempDir::new("evidence-and-finish");
        let calls = Arc::new(AtomicUsize::new(0));

        for (scenario, expected_decision) in [("correct", "accepted"), ("flawed", "rejected")] {
            let (start_exec, start_json) = run_with_observation(
                &["start", scenario],
                dir.path(),
                OriginEnv::Value(ORIGIN_A.to_string()),
                b"",
                TransportObservation::CleanExit,
                Arc::clone(&calls),
            );
            assert_eq!(start_exec.exit_code, 0);
            assert_eq!(start_json["delivery_outcome"], "success");
            assert_eq!(start_json["notification_status"], "accepted");
            assert_eq!(start_json["review_status"], "awaiting_review");
            assert_eq!(start_json["ack_status"], "not_recorded");
            let run_id = start_json["run_id"].as_str().unwrap().to_string();

            let (claim_exec, claim_json) = run_cli_no_start(
                &["claim", &run_id],
                dir.path(),
                OriginEnv::Value(ORIGIN_A.to_string()),
                b"",
            );
            assert_eq!(claim_exec.exit_code, 0);
            assert_eq!(claim_json["review_status"], "review_claimed");
            let receipt_val = claim_json["claim_receipt"].clone();
            assert!(receipt_val.is_object());
            let receipt_json_bytes = serde_json::to_vec(&receipt_val).unwrap();

            // Verbatim claim_receipt handoff into `evidence` stdin.
            let (ev_exec, ev_json) = run_cli_no_start(
                &["evidence", &run_id],
                dir.path(),
                OriginEnv::Value(ORIGIN_A.to_string()),
                &receipt_json_bytes,
            );
            assert_eq!(ev_exec.exit_code, 0);
            assert_eq!(ev_json["delivery_outcome"], "success");
            assert_eq!(ev_json["notification_status"], "accepted");
            assert_eq!(ev_json["review_status"], "review_claimed");
            assert_eq!(ev_json["ack_status"], "not_recorded");
            assert!(
                ev_json["original_task_criteria"]["task_spec_json"]
                    .as_str()
                    .is_some()
            );
            assert_eq!(ev_json["untrusted_delivery_evidence"]["untrusted"], true);
            assert_eq!(
                ev_json["untrusted_delivery_evidence"]["kind"],
                "success_candidate"
            );
            assert!(ev_json["untrusted_delivery_evidence"]["success_candidate"].is_object());
            assert!(
                ev_json["untrusted_delivery_evidence"]
                    .get("execution_failure")
                    .is_none()
            );
            // Must not expose scenario labels or precomputed verdict.
            assert_no_sensitive_leak(
                &ev_exec.stdout_json,
                &["\"scenario\"", "\"verdict\"", "\"flawed\"", "\"correct\""],
            );

            // Verbatim claim_receipt embedded into `finish` stdin.
            let finish_input = json!({
                "claim_receipt": receipt_val,
                "decision": expected_decision,
                "reason": "Independent check against Gregorian leap-year rules.",
                "evidence": "Checked 2023, 2024, 1900, 2000, and 2100 against criteria."
            })
            .to_string();
            let (fin_exec, fin_json) = run_cli_no_start(
                &["finish", &run_id],
                dir.path(),
                OriginEnv::Value(ORIGIN_A.to_string()),
                finish_input.as_bytes(),
            );
            assert_eq!(fin_exec.exit_code, 0);
            assert_eq!(fin_json["ok"], true);
            assert_eq!(fin_json["delivery_outcome"], "success");
            assert_eq!(fin_json["notification_status"], "unknown");
            assert_eq!(fin_json["review_status"], expected_decision);
            assert_eq!(fin_json["ack_status"], "recorded");
            assert_eq!(fin_json["resolution_decision"], expected_decision);
        }
    }

    #[test]
    fn cli_failure_delivery_requires_failure_explained_and_omits_success_candidate() {
        let dir = ScopedTempDir::new("failure-explained");
        let calls = Arc::new(AtomicUsize::new(0));

        let (start_exec, start_json) = run_with_observation(
            &["start", "failure"],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            b"",
            TransportObservation::CleanExit,
            Arc::clone(&calls),
        );
        assert_eq!(start_exec.exit_code, 0);
        assert_eq!(start_json["delivery_outcome"], "failure");
        assert_eq!(start_json["review_status"], "awaiting_explanation");
        let run_id = start_json["run_id"].as_str().unwrap().to_string();

        let (claim_exec, claim_json) = run_cli_no_start(
            &["claim", &run_id],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            b"",
        );
        assert_eq!(claim_exec.exit_code, 0);
        let receipt_val = claim_json["claim_receipt"].clone();
        let receipt_bytes = serde_json::to_vec(&receipt_val).unwrap();

        let (ev_exec, ev_json) = run_cli_no_start(
            &["evidence", &run_id],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            &receipt_bytes,
        );
        assert_eq!(ev_exec.exit_code, 0);
        assert_eq!(ev_json["delivery_outcome"], "failure");
        assert_eq!(ev_json["allowed_decisions"], json!(["failure_explained"]));
        assert_eq!(ev_json["untrusted_delivery_evidence"]["untrusted"], true);
        assert_eq!(
            ev_json["untrusted_delivery_evidence"]["kind"],
            "execution_failure"
        );
        assert!(
            ev_json["untrusted_delivery_evidence"]
                .get("success_candidate")
                .is_none()
        );
        assert!(ev_json["untrusted_delivery_evidence"]["execution_failure"].is_object());

        for invalid_decision in ["accepted", "rejected"] {
            let bad_finish = json!({
                "claim_receipt": receipt_val,
                "decision": invalid_decision,
                "reason": "Invalid attempt for failed delivery.",
                "evidence": "Failure detail was observed."
            })
            .to_string();
            let (bad_exec, bad_json) = run_cli_no_start(
                &["finish", &run_id],
                dir.path(),
                OriginEnv::Value(ORIGIN_A.to_string()),
                bad_finish.as_bytes(),
            );
            assert_eq!(bad_exec.exit_code, 1);
            assert_eq!(bad_json["diagnostic_code"], "invalid_decision_for_outcome");
        }

        let ok_finish = json!({
            "claim_receipt": receipt_val,
            "decision": "failure_explained",
            "reason": "Execution failed with reported error code before candidate output.",
            "evidence": "Inspected failure_code and summary in untrusted execution_failure payload."
        })
        .to_string();
        let (fin_exec, fin_json) = run_cli_no_start(
            &["finish", &run_id],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            ok_finish.as_bytes(),
        );
        assert_eq!(fin_exec.exit_code, 0);
        assert_eq!(fin_json["delivery_outcome"], "failure");
        assert_eq!(fin_json["review_status"], "failure_explained");
        assert_eq!(fin_json["ack_status"], "recorded");
    }

    #[test]
    fn cli_rejects_duplicate_claim_and_duplicate_finish() {
        let dir = ScopedTempDir::new("duplicate-ops");
        let calls = Arc::new(AtomicUsize::new(0));

        let (start_exec, start_json) = run_with_observation(
            &["start", "correct"],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            b"",
            TransportObservation::CleanExit,
            Arc::clone(&calls),
        );
        assert_eq!(start_exec.exit_code, 0);
        let run_id = start_json["run_id"].as_str().unwrap().to_string();

        let (claim1, claim1_json) = run_cli_no_start(
            &["claim", &run_id],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            b"",
        );
        assert_eq!(claim1.exit_code, 0);
        assert!(claim1_json["claim_receipt"].is_object());

        let (claim2, claim2_json) = run_cli_no_start(
            &["claim", &run_id],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            b"",
        );
        assert_eq!(claim2.exit_code, 1);
        assert_eq!(claim2_json["diagnostic_code"], "already_claimed");
        assert!(claim2_json.get("claim_receipt").is_none());

        let finish_payload = json!({
            "claim_receipt": claim1_json["claim_receipt"],
            "decision": "accepted",
            "reason": "Verified all required years.",
            "evidence": "All five leap-year checks matched criteria."
        })
        .to_string();

        let (fin1, _fin1_json) = run_cli_no_start(
            &["finish", &run_id],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            finish_payload.as_bytes(),
        );
        assert_eq!(fin1.exit_code, 0);

        let (fin2, fin2_json) = run_cli_no_start(
            &["finish", &run_id],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            finish_payload.as_bytes(),
        );
        assert_eq!(fin2.exit_code, 1);
        assert_eq!(fin2_json["diagnostic_code"], "already_completed");
        assert_eq!(fin2_json["review_status"], "resolved");
        assert_eq!(fin2_json["ack_status"], "recorded");
    }

    #[test]
    fn cli_rejects_cross_run_and_tampered_claim_receipts() {
        let dir = ScopedTempDir::new("cross-receipt");
        let calls = Arc::new(AtomicUsize::new(0));

        let (_, start_a) = run_with_observation(
            &["start", "correct"],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            b"",
            TransportObservation::CleanExit,
            Arc::clone(&calls),
        );
        let (_, start_b) = run_with_observation(
            &["start", "correct"],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            b"",
            TransportObservation::CleanExit,
            Arc::clone(&calls),
        );
        let run_a = start_a["run_id"].as_str().unwrap().to_string();
        let run_b = start_b["run_id"].as_str().unwrap().to_string();

        let (_, claim_a) = run_cli_no_start(
            &["claim", &run_a],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            b"",
        );
        let (_, claim_b) = run_cli_no_start(
            &["claim", &run_b],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            b"",
        );
        let receipt_a = claim_a["claim_receipt"].clone();
        let receipt_a_bytes = serde_json::to_vec(&receipt_a).unwrap();

        // Cross-run receipt rejected at input validation before execution (exit 2).
        let (ev_cross, ev_cross_json) = run_cli_no_start(
            &["evidence", &run_b],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            &receipt_a_bytes,
        );
        assert_eq!(ev_cross.exit_code, 2);
        assert_eq!(
            ev_cross_json["diagnostic_code"],
            "claim_receipt_run_id_mismatch"
        );

        let fin_cross_body = json!({
            "claim_receipt": receipt_a,
            "decision": "accepted",
            "reason": "Cross receipt test.",
            "evidence": "Cross receipt evidence."
        })
        .to_string();
        let (fin_cross, fin_cross_json) = run_cli_no_start(
            &["finish", &run_b],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            fin_cross_body.as_bytes(),
        );
        assert_eq!(fin_cross.exit_code, 2);
        assert_eq!(
            fin_cross_json["diagnostic_code"],
            "claim_receipt_run_id_mismatch"
        );

        // Tampered binding_digest with matching run_id rejected by core verification (exit 1).
        let mut tampered_b = claim_b["claim_receipt"].clone();
        tampered_b["binding_digest"] = claim_a["claim_receipt"]["binding_digest"].clone();
        let tampered_bytes = serde_json::to_vec(&tampered_b).unwrap();
        let (ev_tampered, ev_tampered_json) = run_cli_no_start(
            &["evidence", &run_b],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            &tampered_bytes,
        );
        assert_eq!(ev_tampered.exit_code, 1);
        assert_eq!(
            ev_tampered_json["diagnostic_code"],
            "claim_receipt_mismatch"
        );
    }

    #[test]
    fn cli_rejects_malformed_oversized_duplicate_key_and_blank_stdin() {
        let dir = ScopedTempDir::new("malformed-stdin");
        let calls = Arc::new(AtomicUsize::new(0));
        let (_, start_json) = run_with_observation(
            &["start", "correct"],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            b"",
            TransportObservation::CleanExit,
            Arc::clone(&calls),
        );
        let run_id = start_json["run_id"].as_str().unwrap().to_string();
        let (_, claim_json) = run_cli_no_start(
            &["claim", &run_id],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            b"",
        );
        let receipt = claim_json["claim_receipt"].clone();
        let receipt_text = serde_json::to_string(&receipt).unwrap();

        // Oversized stdin (> 64 KiB).
        let oversized = vec![b' '; MAX_STDIN_BYTES + 1];
        let (over_ev, over_ev_json) = run_cli_no_start(
            &["evidence", &run_id],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            &oversized,
        );
        assert_eq!(over_ev.exit_code, 2);
        assert_eq!(over_ev_json["diagnostic_code"], "stdin_too_large");

        // Invalid UTF-8.
        let (utf8_exec, utf8_json) = run_cli_no_start(
            &["evidence", &run_id],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            &[0xff, 0xfe, 0xfd],
        );
        assert_eq!(utf8_exec.exit_code, 2);
        assert_eq!(utf8_json["diagnostic_code"], "stdin_invalid_utf8");

        // Duplicate JSON key.
        let dup_ev = "{\"version\":1,\"version\":1}";
        let (dup_exec, dup_json) = run_cli_no_start(
            &["evidence", &run_id],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            dup_ev.as_bytes(),
        );
        assert_eq!(dup_exec.exit_code, 2);
        assert_eq!(dup_json["diagnostic_code"], "stdin_duplicate_key");

        // Trailing data.
        let trailing = format!("{receipt_text} {{}}");
        let (trail_exec, trail_json) = run_cli_no_start(
            &["evidence", &run_id],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            trailing.as_bytes(),
        );
        assert_eq!(trail_exec.exit_code, 2);
        assert_eq!(trail_json["diagnostic_code"], "stdin_trailing_data");

        // Unknown field on finish.
        let unknown_finish = json!({
            "claim_receipt": receipt,
            "decision": "accepted",
            "reason": "ok",
            "evidence": "ok",
            "unexpected_secret_key": "do-not-echo"
        })
        .to_string();
        let (unk_exec, unk_json) = run_cli_no_start(
            &["finish", &run_id],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            unknown_finish.as_bytes(),
        );
        assert_eq!(unk_exec.exit_code, 2);
        assert_eq!(unk_json["diagnostic_code"], "stdin_unknown_field");
        assert_no_sensitive_leak(
            &unk_exec.stdout_json,
            &["unexpected_secret_key", "do-not-echo"],
        );

        // Blank reason and blank evidence on finish.
        for (reason, evidence) in [("   \t\n", "valid evidence"), ("valid reason", "  ")] {
            let blank_finish = json!({
                "claim_receipt": claim_json["claim_receipt"],
                "decision": "accepted",
                "reason": reason,
                "evidence": evidence
            })
            .to_string();
            let (blank_exec, blank_json) = run_cli_no_start(
                &["finish", &run_id],
                dir.path(),
                OriginEnv::Value(ORIGIN_A.to_string()),
                blank_finish.as_bytes(),
            );
            assert_eq!(blank_exec.exit_code, 2);
            assert_eq!(blank_json["diagnostic_code"], "stdin_blank_review_text");
        }
    }

    #[test]
    fn cli_reports_ack_pending_verify_only_without_allowing_re_review() {
        let dir = ScopedTempDir::new("ack-pending");
        let calls = Arc::new(AtomicUsize::new(0));
        let (_, start_json) = run_with_observation(
            &["start", "correct"],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            b"",
            TransportObservation::CleanExit,
            Arc::clone(&calls),
        );
        let run_id_str = start_json["run_id"].as_str().unwrap().to_string();
        let (_, claim_json) = run_cli_no_start(
            &["claim", &run_id_str],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            b"",
        );
        let receipt: ClaimReceipt =
            serde_json::from_value(claim_json["claim_receipt"].clone()).unwrap();

        // Persist resolution without ACK using the public protocol API to simulate ack_pending.
        let mut clock = UtcClock::new();
        let resolved_at = clock.next_timestamp().unwrap();
        record_resolution(
            dir.path(),
            RecordResolutionInput {
                run_id: receipt.run_id.clone(),
                task_id: receipt.task_id.clone(),
                origin_thread_id: receipt.origin_thread_id.clone(),
                message_id: receipt.message_id.clone(),
                delivery_outcome: receipt.delivery_outcome,
                payload_digest: receipt.payload_digest.clone(),
                decision: ResolutionDecision::Accepted,
                reason: NonEmptyText::new("Verified before ACK interruption.").unwrap(),
                evidence: NonEmptyText::new("All five cases verified.").unwrap(),
                resolved_at,
            },
        )
        .expect("record_resolution should succeed");

        let (insp_exec, insp_json) = run_cli_no_start(
            &["inspect", &run_id_str],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            b"",
        );
        assert_eq!(insp_exec.exit_code, 0);
        assert_eq!(insp_json["review_status"], "accepted");
        assert_eq!(insp_json["ack_status"], "pending_verify_only");
        assert_eq!(insp_json["verify_ack_only"], true);

        let finish_payload = json!({
            "claim_receipt": claim_json["claim_receipt"],
            "decision": "rejected",
            "reason": "Attempted re-review.",
            "evidence": "Should be blocked."
        })
        .to_string();
        let (fin_exec, fin_json) = run_cli_no_start(
            &["finish", &run_id_str],
            dir.path(),
            OriginEnv::Value(ORIGIN_A.to_string()),
            finish_payload.as_bytes(),
        );
        assert_eq!(fin_exec.exit_code, 1);
        assert_eq!(fin_json["diagnostic_code"], "ack_pending_verify_only");
        assert_eq!(fin_json["review_status"], "resolved");
        assert_eq!(fin_json["ack_status"], "pending_verify_only");
        assert_eq!(fin_json["verify_ack_only"], true);

        let ack_file = dir
            .path()
            .join(STORE_DIR_NAME)
            .join(RUNS_DIR_NAME)
            .join(&run_id_str)
            .join(ACK_FILE);
        assert!(
            !ack_file.exists(),
            "ack.json must not be created on rejected re-review"
        );
    }

    #[test]
    fn finish_requires_object_before_writing() {
        let dir = ScopedTempDir::new("shape");
        let origin = || OriginEnv::Value(ORIGIN_A.to_string());
        let (_, start) = run_with_observation(
            &["start", "correct"],
            dir.path(),
            origin(),
            b"",
            TransportObservation::CleanExit,
            Arc::new(AtomicUsize::new(0)),
        );
        let id = start["run_id"].as_str().unwrap();
        let (_, claim) = run_cli_no_start(&["claim", id], dir.path(), origin(), b"");
        let c = &claim["claim_receipt"];
        let array = json!([
            c["version"],
            c["run_id"],
            c["task_id"],
            c["origin_thread_id"],
            c["origin_session_uuid"],
            c["message_id"],
            c["event_id"],
            c["delivery_outcome"],
            c["payload_digest"],
            c["claimed_at"],
            c["binding_digest"]
        ]);
        for (receipt, code) in [(&array, 2), (c, 0)] {
            let input = json!({
                "claim_receipt": receipt, "decision": "accepted",
                "reason": "checked", "evidence": "century rules verified"
            });
            let (result, _) = run_cli_no_start(
                &["finish", id],
                dir.path(),
                origin(),
                input.to_string().as_bytes(),
            );
            assert_eq!(result.exit_code, code);
        }
    }
}
