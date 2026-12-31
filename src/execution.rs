use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};

use crate::host::{HostContext, HostError, SessionUuid};
use crate::notification::{NotificationError, NotificationIntentRecord};
use crate::protocol::{DeliveryOutcome, DeliveryRecord, ProtocolError, RunRecord, Timestamp};

const ERROR_VALUE_KEYS: &[&str] = &["error", "tool_error", "error_message", "error_code"];
const FAILURE_BOOL_KEYS: &[&str] = &[
    "is_error",
    "has_error",
    "failed",
    "denied",
    "permission_denied",
    "rejected",
    "cancelled",
    "canceled",
    "timed_out",
];
const FAILURE_STATUS_KEYS: &[&str] = &[
    "status",
    "tool_status",
    "result_status",
    "permission_decision",
    "permission_status",
    "approval",
];
const FAILURE_STATUS_VALUES: &[&str] = &[
    "error",
    "failed",
    "failure",
    "denied",
    "deny",
    "permission_denied",
    "rejected",
    "reject",
    "blocked",
    "cancelled",
    "canceled",
    "timeout",
    "timed_out",
    "aborted",
    "approval_required",
    "requires_approval",
    "pending_approval",
    "confirmation_required",
    "requires_confirmation",
    "payment_required",
    "requires_payment",
    "billing_required",
    "action_required",
    "requires_action",
    "permission_required",
    "requires_permission",
    "quota_exceeded",
    "limit_exceeded",
    "insufficient_credits",
    "upgrade_required",
    "login_required",
    "auth_required",
    "unauthorized",
    "forbidden",
    "retry_required",
];
const ACCEPTED_FINISHED_REASONS: &[&str] = &["", "stop", "completed", "end_turn"];
const REQUIRED_PERMISSION_MODE: &str = "request-review";
const MAX_JSON_SCAN_DEPTH: usize = 16;
const BENIGN_METADATA_EVENTS: &[&str] = &[
    "metadata",
    "usage",
    "heartbeat",
    "ping",
    "telemetry",
    "metrics",
    "progress",
    "keepalive",
    "session_metadata",
];
const BENIGN_ENVELOPE_METADATA_KEYS: &[&str] = &[
    "timestamp",
    "ts",
    "sequence",
    "seq",
    "schema_version",
    "version",
    "trace_id",
    "request_id",
    "client_version",
    "metadata",
    "usage",
];
const EXACT_CONTROL_OR_PAYMENT_KEYS: &[&str] = &[
    "action",
    "actions",
    "control",
    "controls",
    "redirect",
    "handoff",
    "consent",
    "pay",
    "charge",
    "charges",
    "spend",
    "spending",
    "credit",
    "credits",
    "quota",
    "account",
    "accounts",
    "login",
    "reauth",
    "retry",
    "fallback",
    "upgrade",
    "renew",
    "renewal",
    "overage",
    "topup",
    "subscription",
    "subscriptions",
    "purchase",
    "purchases",
    "checkout",
    "billing",
    "payment",
    "payments",
    "approval",
    "approvals",
    "confirm",
    "confirmation",
    "escalate",
    "escalation",
    "toolcalls",
    "toolinfo",
    "toolname",
    "command",
    "commandline",
];
const CONTROL_OR_PAYMENT_KEY_STEMS: &[&str] = &[
    "payment",
    "billing",
    "purchase",
    "checkout",
    "spending",
    "overage",
    "credit",
    "topup",
    "upgrade",
    "subscription",
    "raiselimit",
    "limitincrease",
    "quotaincrease",
    "quotaexceeded",
    "accountswitch",
    "switchaccount",
    "autoswitch",
    "modelprovider",
    "provideroverride",
    "fallback",
    "retry",
    "approval",
    "confirm",
    "consent",
    "permission",
    "bypasssandbox",
    "sandboxbypass",
    "escalat",
    "actionrequired",
    "requiredaction",
    "nextaction",
    "useraction",
    "promptuser",
    "interactiveprompt",
    "controlrequest",
    "loginrequired",
    "authrequired",
    "credential",
    "renew",
];
const AMBIGUOUS_METADATA_EXTRA_KEYS: &[&str] = &[
    "result",
    "init",
    "stepupdate",
    "error",
    "errorcode",
    "errormessage",
    "toolerror",
    "iserror",
    "haserror",
    "failed",
    "denied",
    "rejected",
    "cancelled",
    "canceled",
    "timedout",
    "status",
];

/// Bounded counts of benign non-control metadata observed in a validated AGY NDJSON stream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StreamMetadataCounts {
    pub benign_metadata_events: usize,
    pub benign_metadata_fields: usize,
}

/// Host-supplied facts and captured AGY NDJSON stream for offline assessment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evidence<'a> {
    pub task: &'a str,
    pub origin: &'a str,
    pub session: &'a str,
    pub model: &'a str,
    pub cwd: &'a str,
    pub ndjson: &'a str,
    pub exit_code: i32,
    pub timed_out: bool,
    pub cancelled: bool,
    pub stderr_anomaly: bool,
    pub allowed: &'a [&'a str],
    pub changed: &'a [&'a str],
    pub required: &'a [&'a str],
    pub checks: &'a [(&'a str, i32)],
}

/// Safe, model-content-free error returned by offline execution assessment and bridge validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionError {
    BlankField { field: &'static str },
    BindingMismatch { field: &'static str },
    InvalidSessionUuid(HostError),
    ProcessTimedOut,
    ProcessCancelled,
    StderrAnomaly,
    NonZeroExitCode { exit_code: i32 },
    EmptyAllowedScope,
    EmptyChangedPaths,
    UnsafePath { list: &'static str },
    DuplicatePath { list: &'static str },
    ChangedPathOutOfScope,
    EmptyRequiredChecks,
    BlankCheckName { list: &'static str },
    DuplicateCheckName { list: &'static str },
    FailedCheck { exit_code: i32 },
    MissingRequiredCheck,
    EmptyNdjson,
    MalformedNdjsonLine { line: usize },
    UnknownEnvelope { line: usize },
    UnknownEnvelopeField { line: usize },
    StreamErrorEvent { line: usize },
    MissingInit,
    DuplicateInit { line: usize },
    InvalidInitPayload { line: usize },
    SessionMismatch { line: usize },
    ModelMismatch { line: usize },
    CwdMismatch { line: usize },
    InvalidStepUpdate { line: usize },
    InvalidStepState { line: usize },
    InvalidStepType { line: usize },
    MissingToolIdentity { line: usize },
    InconsistentToolIdentity { line: usize },
    UnpairedToolDone { line: usize, step_index: u64 },
    DuplicateToolActive { line: usize, step_index: u64 },
    StepTypeMismatch { line: usize, step_index: u64 },
    ToolIdentityMismatch { line: usize, step_index: u64 },
    StepUpdateAfterDone { line: usize, step_index: u64 },
    StepError { line: usize, step_index: u64 },
    UnfinishedStep { step_index: u64 },
    MissingResult,
    DuplicateResult { line: usize },
    PostTerminalEvent { line: usize },
    InvalidResultPayload { line: usize },
    NonSuccessResultStatus { line: usize },
    InvalidFinishedReason { line: usize },
    ConflictingControlRequest { line: usize },
    InvalidProtocolRecord(ProtocolError),
    InvalidHostContext(HostError),
    HostOriginMismatch,
    NonSuccessDeliveryOutcome,
    Notification(NotificationError),
}

impl fmt::Display for ExecutionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BlankField { field } => write!(f, "required field '{field}' must not be blank"),
            Self::BindingMismatch { field } => write!(f, "binding mismatch for field '{field}'"),
            Self::InvalidSessionUuid(err) => write!(f, "invalid AGY session UUID: {err}"),
            Self::ProcessTimedOut => write!(f, "host observed execution timeout"),
            Self::ProcessCancelled => write!(f, "host observed execution cancellation"),
            Self::StderrAnomaly => write!(f, "host observed stderr anomaly"),
            Self::NonZeroExitCode { exit_code } => {
                write!(f, "host observed non-zero exit code ({exit_code})")
            }
            Self::EmptyAllowedScope => write!(f, "approved path scope must not be empty"),
            Self::EmptyChangedPaths => write!(f, "changed path list must not be empty"),
            Self::UnsafePath { list } => {
                write!(f, "unsafe repo-relative path in '{list}'")
            }
            Self::DuplicatePath { list } => write!(f, "duplicate path in '{list}'"),
            Self::ChangedPathOutOfScope => {
                write!(f, "changed path is outside the approved scope")
            }
            Self::EmptyRequiredChecks => write!(f, "required checks list must not be empty"),
            Self::BlankCheckName { list } => {
                write!(f, "blank or untrimmed check name in '{list}'")
            }
            Self::DuplicateCheckName { list } => write!(f, "duplicate check name in '{list}'"),
            Self::FailedCheck { exit_code } => {
                write!(f, "independent check failed with exit code ({exit_code})")
            }
            Self::MissingRequiredCheck => write!(f, "one or more required checks are missing"),
            Self::EmptyNdjson => write!(f, "AGY NDJSON stream is empty"),
            Self::MalformedNdjsonLine { line } => {
                write!(f, "malformed NDJSON envelope on line {line}")
            }
            Self::UnknownEnvelope { line } => write!(f, "unknown NDJSON envelope on line {line}"),
            Self::UnknownEnvelopeField { line } => {
                write!(f, "unexpected envelope field on line {line}")
            }
            Self::StreamErrorEvent { line } => write!(f, "AGY stream error event on line {line}"),
            Self::MissingInit => write!(f, "AGY stream missing initial 'init' event"),
            Self::DuplicateInit { line } => write!(f, "duplicate 'init' event on line {line}"),
            Self::InvalidInitPayload { line } => write!(f, "invalid 'init' payload on line {line}"),
            Self::SessionMismatch { line } => {
                write!(f, "session UUID mismatch on NDJSON line {line}")
            }
            Self::ModelMismatch { line } => write!(f, "pinned model mismatch on line {line}"),
            Self::CwdMismatch { line } => write!(f, "pinned cwd mismatch on line {line}"),
            Self::InvalidStepUpdate { line } => {
                write!(f, "invalid 'step_update' payload on line {line}")
            }
            Self::InvalidStepState { line } => write!(f, "invalid step state on line {line}"),
            Self::InvalidStepType { line } => write!(f, "invalid step type on line {line}"),
            Self::MissingToolIdentity { line } => {
                write!(f, "tool step missing identity on line {line}")
            }
            Self::InconsistentToolIdentity { line } => {
                write!(f, "inconsistent tool identity fields on line {line}")
            }
            Self::UnpairedToolDone { line, step_index } => write!(
                f,
                "unpaired tool DONE without prior ACTIVE at step_index {step_index} on line {line}"
            ),
            Self::DuplicateToolActive { line, step_index } => write!(
                f,
                "duplicate tool ACTIVE at step_index {step_index} on line {line}"
            ),
            Self::StepTypeMismatch { line, step_index } => write!(
                f,
                "step type changed at step_index {step_index} on line {line}"
            ),
            Self::ToolIdentityMismatch { line, step_index } => write!(
                f,
                "tool identity mismatch between ACTIVE and DONE at step_index {step_index} on line {line}"
            ),
            Self::StepUpdateAfterDone { line, step_index } => write!(
                f,
                "step update received after DONE at step_index {step_index} on line {line}"
            ),
            Self::StepError { line, step_index } => write!(
                f,
                "step reported failure, denial, or tool error at step_index {step_index} on line {line}"
            ),
            Self::UnfinishedStep { step_index } => {
                write!(
                    f,
                    "step_index {step_index} did not reach DONE before result"
                )
            }
            Self::MissingResult => write!(f, "AGY stream missing terminal 'result' event"),
            Self::DuplicateResult { line } => {
                write!(f, "duplicate terminal 'result' event on line {line}")
            }
            Self::PostTerminalEvent { line } => {
                write!(f, "unexpected event after terminal 'result' on line {line}")
            }
            Self::InvalidResultPayload { line } => {
                write!(f, "invalid 'result' payload on line {line}")
            }
            Self::NonSuccessResultStatus { line } => {
                write!(f, "terminal 'result' status is not SUCCESS on line {line}")
            }
            Self::InvalidFinishedReason { line } => {
                write!(f, "unacceptable 'finished_reason' on line {line}")
            }
            Self::ConflictingControlRequest { line } => {
                write!(
                    f,
                    "conflicting structured control or payment request on line {line}"
                )
            }
            Self::InvalidProtocolRecord(err) => write!(f, "invalid protocol record: {err}"),
            Self::InvalidHostContext(err) => write!(f, "invalid host context: {err}"),
            Self::HostOriginMismatch => {
                write!(f, "host context origin thread does not match run record")
            }
            Self::NonSuccessDeliveryOutcome => {
                write!(
                    f,
                    "success notification intent requires a DeliveryOutcome::Success delivery record"
                )
            }
            Self::Notification(err) => write!(f, "failed to prepare notification intent: {err}"),
        }
    }
}

impl std::error::Error for ExecutionError {}

/// Validated captured AGY turn transcript bound to its canonical `init` session,
/// pinned model, and pinned working directory.
///
/// Connects Phase 1 capture (such as `pairtern::native::capture_agy`) to Phase 2
/// offline assessment (`Evidence`, `assess`, and `prepare_success_notification_intent`)
/// once the trusted host supplies real independent changed-path and check facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedTurn<'a> {
    session: SessionUuid,
    model: &'a str,
    cwd: &'a str,
    ndjson: &'a str,
    metadata: StreamMetadataCounts,
}

impl<'a> CapturedTurn<'a> {
    /// Validates a captured AGY NDJSON transcript against the pinned `model` and `cwd`
    /// and binds it to the canonical non-nil session UUID supplied by the initial `init` event.
    ///
    /// Only pass transcripts captured from a clean process execution; host process anomalies
    /// (non-zero exit, timeout, cancellation, or stderr anomalies) must still be rejected.
    pub fn parse(model: &'a str, cwd: &'a str, ndjson: &'a str) -> Result<Self, ExecutionError> {
        if model.trim().is_empty() {
            return Err(ExecutionError::BlankField { field: "model" });
        }
        if cwd.trim().is_empty() {
            return Err(ExecutionError::BlankField { field: "cwd" });
        }
        let (session, metadata) = validate_captured_stream_with_metadata(ndjson, None, model, cwd)?;
        Ok(Self {
            session,
            model,
            cwd,
            ndjson,
            metadata,
        })
    }

    pub fn session(&self) -> &SessionUuid {
        &self.session
    }

    pub fn model(&self) -> &'a str {
        self.model
    }

    pub fn cwd(&self) -> &'a str {
        self.cwd
    }

    pub fn ndjson(&self) -> &'a str {
        self.ndjson
    }

    pub fn metadata(&self) -> StreamMetadataCounts {
        self.metadata
    }

    /// Builds an `Evidence` bound to this captured transcript's exact `session`, `model`,
    /// `cwd`, and `ndjson`, paired with host-supplied independent scope and check facts.
    ///
    /// Does not fabricate checks, changed paths, approval, or queue receipts.
    pub fn evidence<'b>(
        &'b self,
        task: &'b str,
        origin: &'b str,
        allowed: &'b [&'b str],
        changed: &'b [&'b str],
        required: &'b [&'b str],
        checks: &'b [(&'b str, i32)],
    ) -> Evidence<'b> {
        Evidence {
            task,
            origin,
            session: self.session.as_str(),
            model: self.model,
            cwd: self.cwd,
            ndjson: self.ndjson,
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

    /// Assesses this captured transcript together with host-supplied independent facts.
    pub fn assess(
        &self,
        expected_task: &str,
        expected_origin: &str,
        allowed: &[&str],
        changed: &[&str],
        required: &[&str],
        checks: &[(&str, i32)],
    ) -> Result<(), ExecutionError> {
        let evidence = self.evidence(
            expected_task,
            expected_origin,
            allowed,
            changed,
            required,
            checks,
        );
        assess(expected_task, expected_origin, &evidence)
    }

    /// Validates protocol records, bound host origin, and this captured transcript with
    /// host-supplied independent facts, returning an in-memory `NotificationIntentRecord`.
    ///
    /// Performs no persistence, queuing, notification dispatch, or automatic change application.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_success_notification_intent(
        &self,
        run: &RunRecord,
        delivery: &DeliveryRecord,
        host_ctx: &HostContext,
        created_at: Timestamp,
        allowed: &[&str],
        changed: &[&str],
        required: &[&str],
        checks: &[(&str, i32)],
    ) -> Result<NotificationIntentRecord, ExecutionError> {
        let evidence = self.evidence(
            run.task_id.as_str(),
            run.origin_thread_id.as_str(),
            allowed,
            changed,
            required,
            checks,
        );
        prepare_success_notification_intent(run, delivery, host_ctx, created_at, &evidence)
    }
}

/// Assesses an AGY execution purely offline from host-supplied facts and captured NDJSON.
///
/// Returning `Ok(())` means only that the execution passed offline readiness checks for
/// independent review; it does not apply changes, dispatch notifications, or grant approval.
pub fn assess(
    expected_task: &str,
    expected_origin: &str,
    e: &Evidence<'_>,
) -> Result<(), ExecutionError> {
    validate_bindings(expected_task, expected_origin, e)?;
    let session =
        SessionUuid::parse_canonical(e.session).map_err(ExecutionError::InvalidSessionUuid)?;
    validate_process_facts(e)?;
    validate_paths(e.allowed, e.changed)?;
    validate_checks(e.required, e.checks)?;
    validate_captured_stream(e.ndjson, Some(&session), e.model, e.cwd)?;
    Ok(())
}

/// Validates existing protocol records, bound host origin, and AGY execution evidence,
/// then prepares an in-memory success `NotificationIntentRecord` using its existing constructor.
///
/// Performs no persistence, queuing, notification dispatch, or automatic change application.
pub fn prepare_success_notification_intent(
    run: &RunRecord,
    delivery: &DeliveryRecord,
    host_ctx: &HostContext,
    created_at: Timestamp,
    evidence: &Evidence<'_>,
) -> Result<NotificationIntentRecord, ExecutionError> {
    run.validate(&run.run_id)
        .map_err(ExecutionError::InvalidProtocolRecord)?;
    delivery
        .validate_against(run)
        .map_err(ExecutionError::InvalidProtocolRecord)?;
    if delivery.outcome != DeliveryOutcome::Success {
        return Err(ExecutionError::NonSuccessDeliveryOutcome);
    }
    host_ctx
        .validate()
        .map_err(ExecutionError::InvalidHostContext)?;
    if host_ctx.origin_thread_id() != &run.origin_thread_id {
        return Err(ExecutionError::HostOriginMismatch);
    }

    assess(
        run.task_id.as_str(),
        run.origin_thread_id.as_str(),
        evidence,
    )?;

    NotificationIntentRecord::new(run, delivery, host_ctx, created_at)
        .map_err(ExecutionError::Notification)
}

fn validate_bindings(
    expected_task: &str,
    expected_origin: &str,
    e: &Evidence<'_>,
) -> Result<(), ExecutionError> {
    if expected_task.trim().is_empty() {
        return Err(ExecutionError::BlankField {
            field: "expected_task",
        });
    }
    if expected_origin.trim().is_empty() {
        return Err(ExecutionError::BlankField {
            field: "expected_origin",
        });
    }
    if e.task.trim().is_empty() {
        return Err(ExecutionError::BlankField { field: "task" });
    }
    if e.origin.trim().is_empty() {
        return Err(ExecutionError::BlankField { field: "origin" });
    }
    if e.model.trim().is_empty() {
        return Err(ExecutionError::BlankField { field: "model" });
    }
    if e.cwd.trim().is_empty() {
        return Err(ExecutionError::BlankField { field: "cwd" });
    }
    if e.task != expected_task {
        return Err(ExecutionError::BindingMismatch { field: "task" });
    }
    if e.origin != expected_origin {
        return Err(ExecutionError::BindingMismatch { field: "origin" });
    }
    Ok(())
}

fn validate_process_facts(e: &Evidence<'_>) -> Result<(), ExecutionError> {
    if e.timed_out {
        return Err(ExecutionError::ProcessTimedOut);
    }
    if e.cancelled {
        return Err(ExecutionError::ProcessCancelled);
    }
    if e.stderr_anomaly {
        return Err(ExecutionError::StderrAnomaly);
    }
    if e.exit_code != 0 {
        return Err(ExecutionError::NonZeroExitCode {
            exit_code: e.exit_code,
        });
    }
    Ok(())
}

fn validate_paths(allowed: &[&str], changed: &[&str]) -> Result<(), ExecutionError> {
    if allowed.is_empty() {
        return Err(ExecutionError::EmptyAllowedScope);
    }
    if changed.is_empty() {
        return Err(ExecutionError::EmptyChangedPaths);
    }

    let mut allowed_set = BTreeSet::new();
    for &path in allowed {
        validate_safe_repo_relative_path(path, "allowed")?;
        if !allowed_set.insert(path) {
            return Err(ExecutionError::DuplicatePath { list: "allowed" });
        }
    }

    let mut changed_set = BTreeSet::new();
    for &path in changed {
        validate_safe_repo_relative_path(path, "changed")?;
        if !changed_set.insert(path) {
            return Err(ExecutionError::DuplicatePath { list: "changed" });
        }
        if !allowed_set.contains(path) {
            return Err(ExecutionError::ChangedPathOutOfScope);
        }
    }

    Ok(())
}

fn validate_safe_repo_relative_path(path: &str, list: &'static str) -> Result<(), ExecutionError> {
    if path.is_empty()
        || path.trim().is_empty()
        || path != path.trim()
        || path.bytes().any(|b| b < 0x20 || b == 0x7F)
    {
        return Err(ExecutionError::UnsafePath { list });
    }
    if path.contains('\\') || path.contains(':') || path.starts_with('/') || path.ends_with('/') {
        return Err(ExecutionError::UnsafePath { list });
    }
    for segment in path.split('/') {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.eq_ignore_ascii_case(".git")
            || segment.ends_with('.')
            || segment.ends_with(' ')
        {
            return Err(ExecutionError::UnsafePath { list });
        }
    }
    Ok(())
}

fn validate_checks(required: &[&str], checks: &[(&str, i32)]) -> Result<(), ExecutionError> {
    if required.is_empty() {
        return Err(ExecutionError::EmptyRequiredChecks);
    }

    let mut required_set = BTreeSet::new();
    for &name in required {
        if !is_valid_check_name(name) {
            return Err(ExecutionError::BlankCheckName { list: "required" });
        }
        if !required_set.insert(name) {
            return Err(ExecutionError::DuplicateCheckName { list: "required" });
        }
    }

    let mut observed_set = BTreeSet::new();
    for &(name, exit_code) in checks {
        if !is_valid_check_name(name) {
            return Err(ExecutionError::BlankCheckName { list: "checks" });
        }
        if !observed_set.insert(name) {
            return Err(ExecutionError::DuplicateCheckName { list: "checks" });
        }
        if exit_code != 0 {
            return Err(ExecutionError::FailedCheck { exit_code });
        }
    }

    for &req in &required_set {
        if !observed_set.contains(req) {
            return Err(ExecutionError::MissingRequiredCheck);
        }
    }

    Ok(())
}

fn is_valid_check_name(name: &str) -> bool {
    !name.trim().is_empty() && name == name.trim() && !name.bytes().any(|b| b < 0x20 || b == 0x7F)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepKind {
    Tool,
    UserInput,
    AgentResponse,
    SystemMessage,
    Checkpoint,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StepState {
    ToolActive {
        name: String,
        call_id: Option<String>,
    },
    NonToolActive {
        kind: StepKind,
    },
    Done {
        kind: StepKind,
    },
}

pub(crate) fn validate_captured_stream(
    ndjson: &str,
    expected_session: Option<&SessionUuid>,
    expected_model: &str,
    expected_cwd: &str,
) -> Result<SessionUuid, ExecutionError> {
    validate_captured_stream_with_metadata(ndjson, expected_session, expected_model, expected_cwd)
        .map(|(session, _)| session)
}

/// Extracts a strictly validated session UUID from the first `init` envelope only when
/// `model`, `cwd`, `permission_mode == "request-review"`, and canonical UUID checks all pass.
/// Never returns unvalidated or partial session strings.
pub(crate) fn extract_validated_init_session(
    ndjson: &str,
    expected_model: &str,
    expected_cwd: &str,
) -> Option<SessionUuid> {
    let first_line = ndjson.lines().next()?;
    if first_line.trim().is_empty() {
        return None;
    }
    let value: StrictJsonValue = serde_json::from_str(first_line).ok()?;
    let obj = value.as_object()?;
    if obj.get("event").and_then(StrictJsonValue::as_str) != Some("init") {
        return None;
    }
    let mut counts = StreamMetadataCounts::default();
    validate_init_envelope(obj, 1, None, expected_model, expected_cwd, &mut counts).ok()
}

pub(crate) fn validate_captured_stream_with_metadata(
    ndjson: &str,
    expected_session: Option<&SessionUuid>,
    expected_model: &str,
    expected_cwd: &str,
) -> Result<(SessionUuid, StreamMetadataCounts), ExecutionError> {
    if ndjson.is_empty() {
        return Err(ExecutionError::EmptyNdjson);
    }

    let mut bound_session: Option<SessionUuid> = None;
    let mut saw_result = false;
    let mut steps: BTreeMap<u64, StepState> = BTreeMap::new();
    let mut counts = StreamMetadataCounts::default();

    for (idx, line) in ndjson.lines().enumerate() {
        let line_no = idx + 1;
        if line.trim().is_empty() {
            return Err(ExecutionError::MalformedNdjsonLine { line: line_no });
        }

        let value: StrictJsonValue = serde_json::from_str(line)
            .map_err(|_| ExecutionError::MalformedNdjsonLine { line: line_no })?;
        let obj = value
            .as_object()
            .ok_or(ExecutionError::MalformedNdjsonLine { line: line_no })?;

        let event = obj
            .get("event")
            .and_then(StrictJsonValue::as_str)
            .ok_or(ExecutionError::MalformedNdjsonLine { line: line_no })?;

        if saw_result {
            if event == "result" {
                return Err(ExecutionError::DuplicateResult { line: line_no });
            }
            return Err(ExecutionError::PostTerminalEvent { line: line_no });
        }

        match event {
            "init" => {
                if bound_session.is_some() {
                    return Err(ExecutionError::DuplicateInit { line: line_no });
                }
                let session = validate_init_envelope(
                    obj,
                    line_no,
                    expected_session,
                    expected_model,
                    expected_cwd,
                    &mut counts,
                )?;
                bound_session = Some(session);
            }
            "step_update" => {
                let Some(session) = bound_session.as_ref() else {
                    return Err(ExecutionError::MissingInit);
                };
                validate_step_update_envelope(
                    obj,
                    line_no,
                    session.as_str(),
                    &mut steps,
                    &mut counts,
                )?;
            }
            "result" => {
                let Some(session) = bound_session.as_ref() else {
                    return Err(ExecutionError::MissingInit);
                };
                validate_result_envelope(obj, line_no, session.as_str(), &mut counts)?;
                for (&step_index, state) in &steps {
                    if !matches!(state, StepState::Done { .. }) {
                        return Err(ExecutionError::UnfinishedStep { step_index });
                    }
                }
                saw_result = true;
            }
            "error" => {
                return Err(ExecutionError::StreamErrorEvent { line: line_no });
            }
            other if BENIGN_METADATA_EVENTS.contains(&other) => {
                let Some(session) = bound_session.as_ref() else {
                    return Err(ExecutionError::MissingInit);
                };
                validate_benign_metadata_envelope(obj, line_no, other, session.as_str())?;
                counts.benign_metadata_events = counts.benign_metadata_events.saturating_add(1);
            }
            _ => {
                return Err(ExecutionError::UnknownEnvelope { line: line_no });
            }
        }
    }

    let Some(session) = bound_session else {
        return Err(ExecutionError::MissingInit);
    };
    if !saw_result {
        return Err(ExecutionError::MissingResult);
    }
    Ok((session, counts))
}

fn normalize_control_key(key: &str) -> String {
    key.chars()
        .filter(|c| !matches!(c, '_' | '-'))
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn is_control_or_payment_key(key: &str) -> bool {
    let norm = normalize_control_key(key);
    if norm.is_empty() {
        return false;
    }
    EXACT_CONTROL_OR_PAYMENT_KEYS.iter().any(|&k| k == norm)
        || CONTROL_OR_PAYMENT_KEY_STEMS
            .iter()
            .any(|&stem| norm.contains(stem))
}

fn is_ambiguous_control_key(key: &str) -> bool {
    if is_control_or_payment_key(key) {
        return true;
    }
    let norm = normalize_control_key(key);
    AMBIGUOUS_METADATA_EXTRA_KEYS.iter().any(|&k| k == norm)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PayloadAnomaly {
    ConflictingControl,
    StructuredError,
    Malformed,
}

fn scan_object_for_anomalies(
    map: &BTreeMap<String, StrictJsonValue>,
    depth: usize,
    skip_top_keys: &[&str],
    skip_subtree_keys: &[&str],
) -> Result<(), PayloadAnomaly> {
    if depth > MAX_JSON_SCAN_DEPTH {
        return Err(PayloadAnomaly::ConflictingControl);
    }
    for (k, v) in map {
        if depth == 0 && skip_top_keys.contains(&k.as_str()) {
            continue;
        }
        if is_control_or_payment_key(k) {
            return Err(PayloadAnomaly::ConflictingControl);
        }
        if depth == 0 && skip_subtree_keys.contains(&k.as_str()) {
            continue;
        }
        scan_value_for_anomalies(v, depth + 1)?;
    }
    if has_structured_error(map).map_err(|()| PayloadAnomaly::Malformed)? {
        return Err(PayloadAnomaly::StructuredError);
    }
    Ok(())
}

fn scan_value_for_anomalies(val: &StrictJsonValue, depth: usize) -> Result<(), PayloadAnomaly> {
    if depth > MAX_JSON_SCAN_DEPTH {
        return Err(PayloadAnomaly::ConflictingControl);
    }
    match val {
        StrictJsonValue::Null
        | StrictJsonValue::Bool(_)
        | StrictJsonValue::Int(_)
        | StrictJsonValue::Uint(_)
        | StrictJsonValue::Float
        | StrictJsonValue::String(_) => Ok(()),
        StrictJsonValue::Array(items) => {
            for item in items {
                scan_value_for_anomalies(item, depth + 1)?;
            }
            Ok(())
        }
        StrictJsonValue::Object(map) => scan_object_for_anomalies(map, depth, &[], &[]),
    }
}

/// Validates a strict text-only proposal NDJSON stream (used by `handoff develop` and
/// `handoff bundle`), rejecting duplicate JSON keys, conflicting structured control/payment
/// requests at any depth, tool calls, and ambiguous events before accepting success.
#[cfg(windows)]
pub(crate) fn validate_strict_proposal_stream(
    stream: &str,
    expected_model: &str,
    expected_cwd: &std::path::Path,
    max_answer: usize,
) -> Result<(String, Option<u64>), &'static str> {
    let mut session: Option<String> = None;
    let mut answer: Option<(String, Option<u64>)> = None;
    let mut counts = StreamMetadataCounts::default();

    for (idx, line) in stream.lines().enumerate() {
        let line_no = idx + 1;
        if line.trim().is_empty() {
            return Err("stream_invalid");
        }
        let value: StrictJsonValue = serde_json::from_str(line).map_err(|_| "stream_invalid")?;
        let obj = value.as_object().ok_or("stream_invalid")?;
        if answer.is_some() {
            return Err("after_result");
        }
        let event = obj
            .get("event")
            .and_then(StrictJsonValue::as_str)
            .ok_or("unexpected_event")?;

        match event {
            "init" => {
                validate_envelope_keys(obj, line_no, "init", &mut counts)
                    .map_err(|_| "stream_invalid")?;
                let id = obj
                    .get("conversation_id")
                    .and_then(StrictJsonValue::as_str)
                    .ok_or("session")?;
                let init = obj
                    .get("init")
                    .and_then(StrictJsonValue::as_object)
                    .ok_or("provider_binding")?;
                if let Some(nested_conv) = init.get("conversation_id")
                    && !matches!(nested_conv, StrictJsonValue::Null)
                    && nested_conv.as_str() != Some(id)
                {
                    return Err("provider_binding");
                }
                let model = init.get("model").and_then(StrictJsonValue::as_str);
                let perm = init
                    .get("permission_mode")
                    .and_then(StrictJsonValue::as_str);
                let cwd = init
                    .get("cwd")
                    .and_then(StrictJsonValue::as_str)
                    .ok_or("cwd")?;
                if session.is_some()
                    || id.is_empty()
                    || model != Some(expected_model)
                    || perm != Some("strict")
                    || std::path::Path::new(cwd) != expected_cwd
                {
                    return Err("provider_binding");
                }
                scan_object_for_anomalies(init, 0, &["permission_mode"], &[]).map_err(
                    |e| match e {
                        PayloadAnomaly::ConflictingControl => "control_request_rejected",
                        PayloadAnomaly::StructuredError | PayloadAnomaly::Malformed => {
                            "provider_binding"
                        }
                    },
                )?;
                session = Some(id.to_owned());
            }
            "step_update" => {
                let Some(expected_session) = session.as_deref() else {
                    return Err("unexpected_step");
                };
                validate_envelope_keys(obj, line_no, "step_update", &mut counts)
                    .map_err(|_| "stream_invalid")?;
                if let Some(top_conv) = obj.get("conversation_id")
                    && !matches!(top_conv, StrictJsonValue::Null)
                    && top_conv.as_str() != Some(expected_session)
                {
                    return Err("unexpected_step");
                }
                let step = obj
                    .get("step_update")
                    .and_then(StrictJsonValue::as_object)
                    .ok_or("unexpected_step")?;
                if let Some(step_conv) = step.get("conversation_id")
                    && !matches!(step_conv, StrictJsonValue::Null)
                    && step_conv.as_str() != Some(expected_session)
                {
                    return Err("unexpected_step");
                }
                let step_type = step.get("step_type").and_then(StrictJsonValue::as_str);
                let state = step.get("state").and_then(StrictJsonValue::as_str);
                let tool_calls_ok = match step.get("tool_calls") {
                    None | Some(StrictJsonValue::Null) => true,
                    Some(StrictJsonValue::Array(items)) => items.is_empty(),
                    Some(_) => false,
                };
                if !matches!(
                    step_type,
                    Some("user_input" | "agent_response" | "checkpoint")
                ) || matches!(state, Some("ERROR" | "CANCELED" | "CANCELLED"))
                    || !tool_calls_ok
                {
                    return Err("unexpected_step");
                }
                scan_object_for_anomalies(step, 0, &["tool_calls"], &[]).map_err(|e| match e {
                    PayloadAnomaly::ConflictingControl => "control_request_rejected",
                    PayloadAnomaly::StructuredError | PayloadAnomaly::Malformed => {
                        "unexpected_step"
                    }
                })?;
            }
            "result" => {
                let Some(expected_session) = session.as_deref() else {
                    return Err("result_binding");
                };
                validate_envelope_keys(obj, line_no, "result", &mut counts)
                    .map_err(|_| "stream_invalid")?;
                if let Some(top_conv) = obj.get("conversation_id")
                    && !matches!(top_conv, StrictJsonValue::Null)
                    && top_conv.as_str() != Some(expected_session)
                {
                    return Err("result_binding");
                }
                let res = obj
                    .get("result")
                    .and_then(StrictJsonValue::as_object)
                    .ok_or("result_binding")?;
                if res.get("conversation_id").and_then(StrictJsonValue::as_str)
                    != Some(expected_session)
                    || res.get("status").and_then(StrictJsonValue::as_str) != Some("SUCCESS")
                {
                    return Err("result_binding");
                }
                scan_object_for_anomalies(res, 0, &[], &[]).map_err(|e| match e {
                    PayloadAnomaly::ConflictingControl => "control_request_rejected",
                    PayloadAnomaly::StructuredError | PayloadAnomaly::Malformed => "result_binding",
                })?;
                for reason_key in ["finished_reason", "finish_reason"] {
                    if let Some(reason_val) = res.get(reason_key) {
                        match reason_val {
                            StrictJsonValue::Null => {}
                            StrictJsonValue::String(s)
                                if ACCEPTED_FINISHED_REASONS
                                    .iter()
                                    .any(|ok| s.eq_ignore_ascii_case(ok)) => {}
                            _ => return Err("result_binding"),
                        }
                    }
                }
                let text = res
                    .get("response")
                    .and_then(StrictJsonValue::as_str)
                    .ok_or("empty_response")?
                    .trim();
                if text.is_empty() || text.len() > max_answer {
                    return Err("response_size");
                }
                let total_tokens = res
                    .get("usage")
                    .and_then(StrictJsonValue::as_object)
                    .and_then(|u| u.get("total_tokens"))
                    .and_then(StrictJsonValue::as_u64);
                answer = Some((text.to_string(), total_tokens));
            }
            "error" => return Err("provider_error"),
            other if BENIGN_METADATA_EVENTS.contains(&other) => {
                let Some(expected_session) = session.as_deref() else {
                    return Err("unexpected_event");
                };
                validate_benign_metadata_envelope(obj, line_no, other, expected_session).map_err(
                    |err| match err {
                        ExecutionError::StreamErrorEvent { .. } => "provider_error",
                        ExecutionError::SessionMismatch { .. } => "provider_binding",
                        _ => "stream_invalid",
                    },
                )?;
            }
            _ => return Err("unexpected_event"),
        }
    }

    answer.ok_or("missing_result")
}

fn validate_benign_metadata_value(
    val: &StrictJsonValue,
    line: usize,
    depth: usize,
) -> Result<(), ExecutionError> {
    if depth > 4 {
        return Err(ExecutionError::UnknownEnvelopeField { line });
    }
    match val {
        StrictJsonValue::Null
        | StrictJsonValue::Bool(_)
        | StrictJsonValue::Int(_)
        | StrictJsonValue::Uint(_)
        | StrictJsonValue::Float
        | StrictJsonValue::String(_) => Ok(()),
        StrictJsonValue::Array(_) => Err(ExecutionError::UnknownEnvelopeField { line }),
        StrictJsonValue::Object(map) => {
            if has_structured_error(map)
                .map_err(|()| ExecutionError::UnknownEnvelopeField { line })?
            {
                return Err(ExecutionError::StreamErrorEvent { line });
            }
            for (k, v) in map {
                if is_ambiguous_control_key(k) {
                    return Err(ExecutionError::UnknownEnvelopeField { line });
                }
                validate_benign_metadata_value(v, line, depth + 1)?;
            }
            Ok(())
        }
    }
}

fn validate_benign_metadata_envelope(
    obj: &BTreeMap<String, StrictJsonValue>,
    line: usize,
    event_name: &str,
    expected_session: &str,
) -> Result<(), ExecutionError> {
    if has_structured_error(obj).map_err(|()| ExecutionError::UnknownEnvelopeField { line })? {
        return Err(ExecutionError::StreamErrorEvent { line });
    }
    if let Some(top_conv_val) = obj.get("conversation_id")
        && !matches!(top_conv_val, StrictJsonValue::Null)
    {
        let top_conv = top_conv_val
            .as_str()
            .ok_or(ExecutionError::MalformedNdjsonLine { line })?;
        if top_conv != expected_session {
            return Err(ExecutionError::SessionMismatch { line });
        }
    }
    for (key, value) in obj {
        match key.as_str() {
            "event" | "conversation_id" => {}
            k if k == event_name || BENIGN_ENVELOPE_METADATA_KEYS.contains(&k) => {
                validate_benign_metadata_value(value, line, 0)?;
            }
            _ => return Err(ExecutionError::UnknownEnvelopeField { line }),
        }
    }
    Ok(())
}

fn validate_envelope_keys(
    obj: &BTreeMap<String, StrictJsonValue>,
    line: usize,
    payload_key: &str,
    counts: &mut StreamMetadataCounts,
) -> Result<(), ExecutionError> {
    for (key, value) in obj {
        match key.as_str() {
            "event" | "conversation_id" => {}
            k if k == payload_key => {}
            "timestamp" => {
                match value {
                    StrictJsonValue::Null
                    | StrictJsonValue::String(_)
                    | StrictJsonValue::Uint(_)
                    | StrictJsonValue::Int(_)
                    | StrictJsonValue::Float => {}
                    _ => return Err(ExecutionError::MalformedNdjsonLine { line }),
                }
                counts.benign_metadata_fields = counts.benign_metadata_fields.saturating_add(1);
            }
            k if BENIGN_ENVELOPE_METADATA_KEYS.contains(&k) => {
                validate_benign_metadata_value(value, line, 0)?;
                counts.benign_metadata_fields = counts.benign_metadata_fields.saturating_add(1);
            }
            _ => return Err(ExecutionError::UnknownEnvelopeField { line }),
        }
    }
    Ok(())
}

fn validate_init_envelope(
    obj: &BTreeMap<String, StrictJsonValue>,
    line: usize,
    expected_session: Option<&SessionUuid>,
    expected_model: &str,
    expected_cwd: &str,
    counts: &mut StreamMetadataCounts,
) -> Result<SessionUuid, ExecutionError> {
    validate_envelope_keys(obj, line, "init", counts)?;

    let top_conv = obj
        .get("conversation_id")
        .and_then(StrictJsonValue::as_str)
        .ok_or(ExecutionError::InvalidInitPayload { line })?;
    let session = match expected_session {
        Some(expected) => {
            if top_conv != expected.as_str() {
                return Err(ExecutionError::SessionMismatch { line });
            }
            expected.clone()
        }
        None => {
            SessionUuid::parse_canonical(top_conv).map_err(ExecutionError::InvalidSessionUuid)?
        }
    };

    let init = obj
        .get("init")
        .and_then(StrictJsonValue::as_object)
        .ok_or(ExecutionError::InvalidInitPayload { line })?;

    if let Some(nested_conv_val) = init.get("conversation_id")
        && !matches!(nested_conv_val, StrictJsonValue::Null)
    {
        let nested_conv = nested_conv_val
            .as_str()
            .ok_or(ExecutionError::InvalidInitPayload { line })?;
        if nested_conv != session.as_str() {
            return Err(ExecutionError::SessionMismatch { line });
        }
    }

    if has_structured_error(init).map_err(|()| ExecutionError::InvalidInitPayload { line })? {
        return Err(ExecutionError::InvalidInitPayload { line });
    }

    let model = init
        .get("model")
        .and_then(StrictJsonValue::as_str)
        .ok_or(ExecutionError::InvalidInitPayload { line })?;
    if model != expected_model {
        return Err(ExecutionError::ModelMismatch { line });
    }

    let cwd = init
        .get("cwd")
        .and_then(StrictJsonValue::as_str)
        .ok_or(ExecutionError::InvalidInitPayload { line })?;
    if cwd != expected_cwd {
        return Err(ExecutionError::CwdMismatch { line });
    }

    let perm = init
        .get("permission_mode")
        .and_then(StrictJsonValue::as_str)
        .ok_or(ExecutionError::InvalidInitPayload { line })?;
    if perm != REQUIRED_PERMISSION_MODE {
        return Err(ExecutionError::InvalidInitPayload { line });
    }

    scan_object_for_anomalies(init, 0, &["permission_mode"], &[]).map_err(|e| match e {
        PayloadAnomaly::ConflictingControl => ExecutionError::ConflictingControlRequest { line },
        PayloadAnomaly::StructuredError | PayloadAnomaly::Malformed => {
            ExecutionError::InvalidInitPayload { line }
        }
    })?;

    Ok(session)
}

fn validate_step_update_envelope(
    obj: &BTreeMap<String, StrictJsonValue>,
    line: usize,
    expected_session: &str,
    steps: &mut BTreeMap<u64, StepState>,
    counts: &mut StreamMetadataCounts,
) -> Result<(), ExecutionError> {
    validate_envelope_keys(obj, line, "step_update", counts)?;

    if let Some(top_conv_val) = obj.get("conversation_id")
        && !matches!(top_conv_val, StrictJsonValue::Null)
    {
        let top_conv = top_conv_val
            .as_str()
            .ok_or(ExecutionError::InvalidStepUpdate { line })?;
        if top_conv != expected_session {
            return Err(ExecutionError::SessionMismatch { line });
        }
    }

    let update = obj
        .get("step_update")
        .and_then(StrictJsonValue::as_object)
        .ok_or(ExecutionError::InvalidStepUpdate { line })?;

    let conv = update
        .get("conversation_id")
        .and_then(StrictJsonValue::as_str)
        .ok_or(ExecutionError::InvalidStepUpdate { line })?;
    if conv != expected_session {
        return Err(ExecutionError::SessionMismatch { line });
    }

    let step_index = update
        .get("step_index")
        .and_then(StrictJsonValue::as_u64)
        .ok_or(ExecutionError::InvalidStepUpdate { line })?;

    let state = update
        .get("state")
        .and_then(StrictJsonValue::as_str)
        .ok_or(ExecutionError::InvalidStepState { line })?;
    let is_active = match state {
        "ACTIVE" => true,
        "DONE" => false,
        _ => return Err(ExecutionError::InvalidStepState { line }),
    };

    let step_type = update
        .get("step_type")
        .and_then(StrictJsonValue::as_str)
        .ok_or(ExecutionError::InvalidStepType { line })?;
    let kind = match step_type {
        "tool" => StepKind::Tool,
        "user_input" => StepKind::UserInput,
        "agent_response" => StepKind::AgentResponse,
        "system_message" => StepKind::SystemMessage,
        "checkpoint" => StepKind::Checkpoint,
        _ => return Err(ExecutionError::InvalidStepType { line }),
    };

    if has_structured_error(update).map_err(|()| ExecutionError::InvalidStepUpdate { line })? {
        return Err(ExecutionError::StepError { line, step_index });
    }

    let skip_step_keys: &[&str] = if kind == StepKind::Tool {
        &["tool_name", "tool_info"]
    } else {
        &[]
    };
    scan_object_for_anomalies(update, 0, skip_step_keys, &[]).map_err(|e| match e {
        PayloadAnomaly::ConflictingControl => ExecutionError::ConflictingControlRequest { line },
        PayloadAnomaly::StructuredError => ExecutionError::StepError { line, step_index },
        PayloadAnomaly::Malformed => ExecutionError::InvalidStepUpdate { line },
    })?;

    match kind {
        StepKind::Tool => {
            let (tool_name, call_id) = extract_and_validate_tool_info(update, line, step_index)?;
            apply_tool_transition(steps, line, step_index, is_active, tool_name, call_id)?;
        }
        non_tool_kind => {
            apply_non_tool_transition(steps, line, step_index, is_active, non_tool_kind)?;
        }
    }

    Ok(())
}

fn extract_and_validate_tool_info(
    update: &BTreeMap<String, StrictJsonValue>,
    line: usize,
    step_index: u64,
) -> Result<(String, Option<String>), ExecutionError> {
    let top_name = match update.get("tool_name") {
        None | Some(StrictJsonValue::Null) => None,
        Some(StrictJsonValue::String(s)) if !s.trim().is_empty() => Some(s.as_str()),
        Some(_) => return Err(ExecutionError::InvalidStepUpdate { line }),
    };

    let top_call_id = extract_optional_call_id(update, line)?;

    let (info_name, info_call_id) = match update.get("tool_info") {
        None | Some(StrictJsonValue::Null) => (None, None),
        Some(StrictJsonValue::Object(info)) => {
            if has_structured_error(info)
                .map_err(|()| ExecutionError::InvalidStepUpdate { line })?
            {
                return Err(ExecutionError::StepError { line, step_index });
            }
            scan_object_for_anomalies(info, 0, &[], &["parameters"]).map_err(|e| match e {
                PayloadAnomaly::ConflictingControl => {
                    ExecutionError::ConflictingControlRequest { line }
                }
                PayloadAnomaly::StructuredError => ExecutionError::StepError { line, step_index },
                PayloadAnomaly::Malformed => ExecutionError::InvalidStepUpdate { line },
            })?;
            if let Some(StrictJsonValue::Object(result_obj)) = info.get("result")
                && has_structured_error(result_obj)
                    .map_err(|()| ExecutionError::InvalidStepUpdate { line })?
            {
                return Err(ExecutionError::StepError { line, step_index });
            }

            let name = match info.get("name") {
                None | Some(StrictJsonValue::Null) => None,
                Some(StrictJsonValue::String(s)) if !s.trim().is_empty() => Some(s.as_str()),
                Some(_) => return Err(ExecutionError::InvalidStepUpdate { line }),
            };
            let call_id = extract_optional_call_id(info, line)?;
            (name, call_id)
        }
        Some(_) => return Err(ExecutionError::InvalidStepUpdate { line }),
    };

    let name = match (top_name, info_name) {
        (Some(a), Some(b)) if a == b => a.to_string(),
        (Some(_), Some(_)) => return Err(ExecutionError::InconsistentToolIdentity { line }),
        (Some(a), None) => a.to_string(),
        (None, Some(b)) => b.to_string(),
        (None, None) => return Err(ExecutionError::MissingToolIdentity { line }),
    };

    let call_id = match (top_call_id, info_call_id) {
        (Some(a), Some(b)) if a == b => Some(a),
        (Some(_), Some(_)) => return Err(ExecutionError::InconsistentToolIdentity { line }),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };

    Ok((name, call_id))
}

fn extract_optional_call_id(
    obj: &BTreeMap<String, StrictJsonValue>,
    line: usize,
) -> Result<Option<String>, ExecutionError> {
    let mut found: Option<&str> = None;
    for key in ["tool_call_id", "call_id", "id"] {
        match obj.get(key) {
            None | Some(StrictJsonValue::Null) => {}
            Some(StrictJsonValue::String(s)) if !s.trim().is_empty() => {
                if let Some(prev) = found {
                    if prev != s {
                        return Err(ExecutionError::InconsistentToolIdentity { line });
                    }
                } else {
                    found = Some(s.as_str());
                }
            }
            Some(_) => return Err(ExecutionError::InvalidStepUpdate { line }),
        }
    }
    Ok(found.map(ToString::to_string))
}

fn apply_tool_transition(
    steps: &mut BTreeMap<u64, StepState>,
    line: usize,
    step_index: u64,
    is_active: bool,
    tool_name: String,
    call_id: Option<String>,
) -> Result<(), ExecutionError> {
    if is_active {
        match steps.get(&step_index) {
            None => {
                steps.insert(
                    step_index,
                    StepState::ToolActive {
                        name: tool_name,
                        call_id,
                    },
                );
                Ok(())
            }
            Some(StepState::ToolActive { .. }) => {
                Err(ExecutionError::DuplicateToolActive { line, step_index })
            }
            Some(StepState::NonToolActive { .. }) => {
                Err(ExecutionError::StepTypeMismatch { line, step_index })
            }
            Some(StepState::Done { .. }) => {
                Err(ExecutionError::StepUpdateAfterDone { line, step_index })
            }
        }
    } else {
        match steps.get(&step_index) {
            None => Err(ExecutionError::UnpairedToolDone { line, step_index }),
            Some(StepState::ToolActive {
                name: active_name,
                call_id: active_call_id,
            }) => {
                if active_name != &tool_name {
                    return Err(ExecutionError::ToolIdentityMismatch { line, step_index });
                }
                if let (Some(a), Some(b)) = (active_call_id.as_deref(), call_id.as_deref())
                    && a != b
                {
                    return Err(ExecutionError::ToolIdentityMismatch { line, step_index });
                }
                steps.insert(
                    step_index,
                    StepState::Done {
                        kind: StepKind::Tool,
                    },
                );
                Ok(())
            }
            Some(StepState::NonToolActive { .. }) => {
                Err(ExecutionError::StepTypeMismatch { line, step_index })
            }
            Some(StepState::Done { .. }) => {
                Err(ExecutionError::StepUpdateAfterDone { line, step_index })
            }
        }
    }
}

fn apply_non_tool_transition(
    steps: &mut BTreeMap<u64, StepState>,
    line: usize,
    step_index: u64,
    is_active: bool,
    kind: StepKind,
) -> Result<(), ExecutionError> {
    if is_active {
        match steps.get(&step_index) {
            None => {
                steps.insert(step_index, StepState::NonToolActive { kind });
                Ok(())
            }
            Some(StepState::NonToolActive { kind: existing }) if *existing == kind => Ok(()),
            Some(StepState::NonToolActive { .. }) | Some(StepState::ToolActive { .. }) => {
                Err(ExecutionError::StepTypeMismatch { line, step_index })
            }
            Some(StepState::Done { .. }) => {
                Err(ExecutionError::StepUpdateAfterDone { line, step_index })
            }
        }
    } else {
        match steps.get(&step_index) {
            None => {
                steps.insert(step_index, StepState::Done { kind });
                Ok(())
            }
            Some(StepState::NonToolActive { kind: existing }) if *existing == kind => {
                steps.insert(step_index, StepState::Done { kind });
                Ok(())
            }
            Some(StepState::NonToolActive { .. }) | Some(StepState::ToolActive { .. }) => {
                Err(ExecutionError::StepTypeMismatch { line, step_index })
            }
            Some(StepState::Done { .. }) => {
                Err(ExecutionError::StepUpdateAfterDone { line, step_index })
            }
        }
    }
}

fn validate_result_envelope(
    obj: &BTreeMap<String, StrictJsonValue>,
    line: usize,
    expected_session: &str,
    counts: &mut StreamMetadataCounts,
) -> Result<(), ExecutionError> {
    validate_envelope_keys(obj, line, "result", counts)?;

    if let Some(top_conv_val) = obj.get("conversation_id")
        && !matches!(top_conv_val, StrictJsonValue::Null)
    {
        let top_conv = top_conv_val
            .as_str()
            .ok_or(ExecutionError::InvalidResultPayload { line })?;
        if top_conv != expected_session {
            return Err(ExecutionError::SessionMismatch { line });
        }
    }

    let res = obj
        .get("result")
        .and_then(StrictJsonValue::as_object)
        .ok_or(ExecutionError::InvalidResultPayload { line })?;

    let conv = res
        .get("conversation_id")
        .and_then(StrictJsonValue::as_str)
        .ok_or(ExecutionError::InvalidResultPayload { line })?;
    if conv != expected_session {
        return Err(ExecutionError::SessionMismatch { line });
    }

    let status = res
        .get("status")
        .and_then(StrictJsonValue::as_str)
        .ok_or(ExecutionError::InvalidResultPayload { line })?;
    if status != "SUCCESS" {
        return Err(ExecutionError::NonSuccessResultStatus { line });
    }

    scan_object_for_anomalies(res, 0, &[], &[]).map_err(|e| match e {
        PayloadAnomaly::ConflictingControl => ExecutionError::ConflictingControlRequest { line },
        PayloadAnomaly::StructuredError => ExecutionError::NonSuccessResultStatus { line },
        PayloadAnomaly::Malformed => ExecutionError::InvalidResultPayload { line },
    })?;

    let response = res
        .get("response")
        .and_then(StrictJsonValue::as_str)
        .ok_or(ExecutionError::InvalidResultPayload { line })?;
    if response.trim().is_empty() {
        return Err(ExecutionError::InvalidResultPayload { line });
    }

    for reason_key in ["finished_reason", "finish_reason"] {
        if let Some(reason_val) = res.get(reason_key) {
            match reason_val {
                StrictJsonValue::Null => {}
                StrictJsonValue::String(s) => {
                    if !ACCEPTED_FINISHED_REASONS
                        .iter()
                        .any(|ok| s.eq_ignore_ascii_case(ok))
                    {
                        return Err(ExecutionError::InvalidFinishedReason { line });
                    }
                }
                _ => return Err(ExecutionError::InvalidFinishedReason { line }),
            }
        }
    }

    Ok(())
}

fn has_structured_error(obj: &BTreeMap<String, StrictJsonValue>) -> Result<bool, ()> {
    for &key in ERROR_VALUE_KEYS {
        if let Some(val) = obj.get(key) {
            match val {
                StrictJsonValue::Null | StrictJsonValue::Bool(false) => {}
                StrictJsonValue::Uint(0) | StrictJsonValue::Int(0) => {}
                StrictJsonValue::String(s) if s.is_empty() => {}
                StrictJsonValue::Object(map) if map.is_empty() => {}
                _ => return Ok(true),
            }
        }
    }

    for &key in FAILURE_BOOL_KEYS {
        if let Some(val) = obj.get(key) {
            match val {
                StrictJsonValue::Null | StrictJsonValue::Bool(false) => {}
                StrictJsonValue::Bool(true) => return Ok(true),
                _ => return Err(()),
            }
        }
    }

    for &key in FAILURE_STATUS_KEYS {
        if let Some(val) = obj.get(key) {
            match val {
                StrictJsonValue::Null => {}
                StrictJsonValue::Bool(false) if key == "approval" => return Ok(true),
                StrictJsonValue::Bool(true) if key == "approval" => {}
                StrictJsonValue::String(s) => {
                    let trimmed = s.trim();
                    if FAILURE_STATUS_VALUES
                        .iter()
                        .any(|bad| trimmed.eq_ignore_ascii_case(bad))
                    {
                        return Ok(true);
                    }
                }
                _ => {}
            }
        }
    }

    Ok(false)
}

#[derive(Debug, Clone)]
enum StrictJsonValue {
    Null,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Float,
    String(String),
    Array(Vec<StrictJsonValue>),
    Object(BTreeMap<String, StrictJsonValue>),
}

impl StrictJsonValue {
    fn as_object(&self) -> Option<&BTreeMap<String, StrictJsonValue>> {
        match self {
            Self::Object(map) => Some(map),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Uint(v) => Some(*v),
            Self::Int(v) if *v >= 0 => u64::try_from(*v).ok(),
            _ => None,
        }
    }
}

impl<'de> Deserialize<'de> for StrictJsonValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct StrictJsonVisitor;

        impl<'de> Visitor<'de> for StrictJsonVisitor {
            type Value = StrictJsonValue;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a valid JSON value without duplicate object keys")
            }

            fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
                Ok(StrictJsonValue::Bool(v))
            }

            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(StrictJsonValue::Int(v))
            }

            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(StrictJsonValue::Uint(v))
            }

            fn visit_f64<E>(self, _v: f64) -> Result<Self::Value, E> {
                Ok(StrictJsonValue::Float)
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(StrictJsonValue::String(v.to_string()))
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(StrictJsonValue::String(v))
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(StrictJsonValue::Null)
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(StrictJsonValue::Null)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element::<StrictJsonValue>()? {
                    items.push(item);
                }
                Ok(StrictJsonValue::Array(items))
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut entries = BTreeMap::new();
                while let Some((key, value)) = map.next_entry::<String, StrictJsonValue>()? {
                    if entries.contains_key(&key) {
                        return Err(de::Error::custom("duplicate JSON object key"));
                    }
                    entries.insert(key, value);
                }
                Ok(StrictJsonValue::Object(entries))
            }
        }

        deserializer.deserialize_any(StrictJsonVisitor)
    }
}
