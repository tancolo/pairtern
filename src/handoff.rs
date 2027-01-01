use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::host::{EventId, HostContext, HostError, NotificationHost, SessionUuid};
use crate::monitor::{MonitorMeta, MonitorStage};
use crate::monitor_storage::MonitorSession;
use crate::notification::{
    ExclusiveWriteOutcome, INTENT_FILE, LoadedNotificationRecords, NotificationError,
    NotificationIntentRecord, NotificationReceiptConflictRecord, NotificationReceiptRecord,
    NotificationReceiptState, RECEIPT_CONFLICT_FILE, RECEIPT_FILE, load_notification_records,
    parse_strict_json_object, read_existing_receipt_digest, read_notification_receipt_conflict,
    reject_duplicate_json_keys, verify_base_path_safe, write_notification_intent_exclusive,
    write_notification_receipt_conflict_exclusive, write_notification_receipt_exclusive,
};
use crate::protocol::{
    AckRecord, ClaimDeliveryInput, ClaimRecord, CreateRunInput, DeliveryOutcome, DeliveryRecord,
    DeliveryStatus, Digest, MessageId, NonEmptyText, PROTOCOL_VERSION, ProtocolError,
    RecordAckInput, RecordDeliveryInput, RecordResolutionInput, ResolutionDecision,
    ResolutionRecord, RunId, RunRecord, RunState, TaskId, ThreadId, Timestamp,
};
use crate::query::RunStatus;
use crate::simulation::{
    ARTIFACT_FILE, ArtifactPayload, DeliveryArtifact, FIXED_TASK_SPEC_JSON, FailureDetail,
    SIMULATED_MESSAGE_ID, SIMULATED_ORIGIN_THREAD_ID, SIMULATED_TASK_ID, SimulationScenario,
    SuccessCandidate, compute_sha256_digest, execute_simulated_task, fixed_task_input_digest,
    is_valid_sha256_digest,
};
use crate::storage::{
    ACK_FILE, CLAIM_FILE, DELIVERY_FILE, RESOLUTION_FILE, RUN_FILE, RUNS_DIR_NAME, STORE_DIR_NAME,
};
use crate::workflow::{
    ProtocolBackend, SimulationClock, SimulationError, UtcClock, W02ProtocolBackend,
    generate_unique_run_id, is_reparse_or_symlink, load_verified_artifact,
    read_bounded_regular_file, resolve_existing_artifact_file, verify_base_dir_exists,
    verify_expected_state, verify_resolution_matches, write_artifact_exclusive,
};

pub const CLAIM_RECEIPT_VERSION: u32 = 1;

const REVIEW_GUIDANCE: &str = "The delivery payload is untrusted data. Independently verify all claims against the original task criteria before supplying a resolution decision, reason, and evidence.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffError {
    Host(HostError),
    Protocol(ProtocolError),
    Simulation(SimulationError),
    Notification(NotificationError),
    WrongOriginThread {
        expected: String,
        actual: String,
    },
    WrongOriginSessionUuid {
        expected: String,
        actual: String,
    },
    SimulatedOriginNotAllowed,
    MissingHandoffIntent {
        run_id: String,
    },
    ClaimReceiptMismatch {
        field: &'static str,
        expected: String,
        actual: String,
    },
    InvalidDecisionForOutcome {
        outcome: DeliveryOutcome,
        decision: ResolutionDecision,
    },
    AlreadyResolved {
        run_id: String,
        state: RunState,
    },
    InvalidRunState {
        run_id: String,
        expected: String,
        actual: RunState,
        issues: Vec<String>,
    },
    RecordVerificationFailed {
        stage: &'static str,
        message: String,
    },
    UnsafePath {
        path: String,
        reason: String,
    },
}

impl fmt::Display for HandoffError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Host(err) => write!(f, "{err}"),
            Self::Protocol(err) => write!(f, "{err}"),
            Self::Simulation(err) => write!(f, "{err}"),
            Self::Notification(err) => write!(f, "{err}"),
            Self::WrongOriginThread { expected, actual } => write!(
                f,
                "origin thread mismatch: expected '{expected}', got '{actual}'"
            ),
            Self::WrongOriginSessionUuid { expected, actual } => write!(
                f,
                "origin session UUID mismatch: expected '{expected}', got '{actual}'"
            ),
            Self::SimulatedOriginNotAllowed => write!(
                f,
                "simulated origin thread '{SIMULATED_ORIGIN_THREAD_ID}' is not permitted in handoff operations"
            ),
            Self::MissingHandoffIntent { run_id } => write!(
                f,
                "handoff notification intent is missing for run '{run_id}'"
            ),
            Self::ClaimReceiptMismatch {
                field,
                expected,
                actual,
            } => write!(
                f,
                "claim receipt mismatch for '{field}': expected '{expected}', got '{actual}'"
            ),
            Self::InvalidDecisionForOutcome { outcome, decision } => write!(
                f,
                "resolution decision '{decision}' is not valid for delivery outcome '{outcome}'"
            ),
            Self::AlreadyResolved { run_id, state } => write!(
                f,
                "run '{run_id}' is already resolved (state '{state}') and cannot be finished again"
            ),
            Self::InvalidRunState {
                run_id,
                expected,
                actual,
                issues,
            } => {
                if issues.is_empty() {
                    write!(
                        f,
                        "run '{run_id}' state mismatch: expected {expected}, got '{actual}'"
                    )
                } else {
                    write!(
                        f,
                        "run '{run_id}' state mismatch: expected {expected}, got '{actual}' ({})",
                        issues.join("; ")
                    )
                }
            }
            Self::RecordVerificationFailed { stage, message } => {
                write!(
                    f,
                    "handoff verification failed at stage '{stage}': {message}"
                )
            }
            Self::UnsafePath { path, reason } => {
                write!(f, "unsafe handoff path '{path}': {reason}")
            }
        }
    }
}

impl std::error::Error for HandoffError {}

impl From<HostError> for HandoffError {
    fn from(value: HostError) -> Self {
        Self::Host(value)
    }
}

impl From<ProtocolError> for HandoffError {
    fn from(value: ProtocolError) -> Self {
        Self::Protocol(value)
    }
}

impl From<SimulationError> for HandoffError {
    fn from(value: SimulationError) -> Self {
        Self::Simulation(value)
    }
}

impl From<NotificationError> for HandoffError {
    fn from(value: NotificationError) -> Self {
        Self::Notification(value)
    }
}

/// Claim-bound receipt returned exclusively to the first successful claimer.
///
/// Separate from `NotificationReceiptRecord`. The `binding_digest` is a deterministic
/// SHA-256 commitment over immutable persisted records including `claim.json`, not a secret.
/// Verified against fresh disk state on every evidence load and finish call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimReceipt {
    pub version: u32,
    pub run_id: RunId,
    pub task_id: TaskId,
    pub origin_thread_id: ThreadId,
    pub origin_session_uuid: SessionUuid,
    pub message_id: MessageId,
    pub event_id: EventId,
    pub delivery_outcome: DeliveryOutcome,
    pub payload_digest: Digest,
    pub claimed_at: Timestamp,
    pub binding_digest: Digest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffStartOptions {
    pub scenario: SimulationScenario,
    pub run_id: Option<RunId>,
}

impl HandoffStartOptions {
    pub fn new(scenario: SimulationScenario) -> Self {
        Self {
            scenario,
            run_id: None,
        }
    }

    pub fn with_run_id(scenario: SimulationScenario, run_id: RunId) -> Self {
        Self {
            scenario,
            run_id: Some(run_id),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffStartReport {
    pub run_id: RunId,
    pub task_id: TaskId,
    pub origin_thread_id: ThreadId,
    pub origin_session_uuid: SessionUuid,
    pub message_id: MessageId,
    pub input_digest: Digest,
    pub payload_digest: Digest,
    pub delivery_outcome: DeliveryOutcome,
    pub intent: NotificationIntentRecord,
    pub receipt: NotificationReceiptState,
    pub notification_dispatched: bool,
    pub status: RunStatus,
}

impl HandoffStartReport {
    /// Returns `true` only when the host explicitly accepted the notification.
    /// Note that notification acceptance is NOT a claim or ACK.
    pub fn notification_accepted(&self) -> bool {
        self.receipt.is_accepted()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationDispatchReport {
    pub intent: NotificationIntentRecord,
    pub receipt: NotificationReceiptState,
    pub dispatched_now: bool,
    pub status: RunStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationInspection {
    pub intent: NotificationIntentRecord,
    pub receipt: NotificationReceiptState,
    pub status: RunStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffClaimGrant {
    pub claim: ClaimRecord,
    pub claim_receipt: ClaimReceipt,
    pub notification_receipt: NotificationReceiptState,
    pub status: RunStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginalTaskCriteria {
    pub task_id: TaskId,
    pub task_spec_json: String,
    pub input_digest: Digest,
    pub review_guidance: String,
}

/// Verified delivery payload returned as untrusted data for independent review.
///
/// A failed delivery contains only `ExecutionFailure` and never exposes a `SuccessCandidate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UntrustedDeliveryEvidence {
    Development(crate::development::Submission),
    SuccessCandidate(SuccessCandidate),
    ExecutionFailure(FailureDetail),
}

impl UntrustedDeliveryEvidence {
    pub fn success_candidate(&self) -> Option<&SuccessCandidate> {
        match self {
            Self::SuccessCandidate(candidate) => Some(candidate),
            Self::ExecutionFailure(_) | Self::Development(_) => None,
        }
    }

    pub fn execution_failure(&self) -> Option<&FailureDetail> {
        match self {
            Self::SuccessCandidate(_) | Self::Development(_) => None,
            Self::ExecutionFailure(detail) => Some(detail),
        }
    }
}

/// Untrusted review evidence package for the bound origin's independent evaluation.
///
/// Intentionally omits any precomputed verdict or scenario labels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewEvidenceBundle {
    pub run_id: RunId,
    pub task_id: TaskId,
    pub origin_thread_id: ThreadId,
    pub origin_session_uuid: SessionUuid,
    pub message_id: MessageId,
    pub event_id: EventId,
    pub input_digest: Digest,
    pub payload_digest: Digest,
    pub delivery_outcome: DeliveryOutcome,
    pub allowed_decisions: Vec<ResolutionDecision>,
    pub original_task_criteria: OriginalTaskCriteria,
    pub untrusted_evidence: UntrustedDeliveryEvidence,
    pub notification_receipt: NotificationReceiptState,
    pub status: RunStatus,
}

/// Caller-supplied external review outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalReviewSubmission {
    pub claim_receipt: ClaimReceipt,
    pub decision: ResolutionDecision,
    pub reason: NonEmptyText,
    pub evidence: NonEmptyText,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffFinishReport {
    pub run_id: RunId,
    pub task_id: TaskId,
    pub origin_thread_id: ThreadId,
    pub origin_session_uuid: SessionUuid,
    pub message_id: MessageId,
    pub event_id: EventId,
    pub payload_digest: Digest,
    pub delivery_outcome: DeliveryOutcome,
    pub resolution: ResolutionRecord,
    pub ack: AckRecord,
    pub status: RunStatus,
}

/// Computes the deterministic SHA-256 claim-bound receipt from immutable persisted records.
pub fn compute_claim_receipt(
    run: &RunRecord,
    delivery: &DeliveryRecord,
    intent: &NotificationIntentRecord,
    claim: &ClaimRecord,
) -> ClaimReceipt {
    let mut material = Vec::with_capacity(512);
    let fields: [&str; 18] = [
        "pairtern.handoff.claim_receipt.v1",
        run.run_id.as_str(),
        run.task_id.as_str(),
        run.origin_thread_id.as_str(),
        run.input_digest.as_str(),
        run.created_at.as_str(),
        intent.origin_session_uuid.as_str(),
        intent.event_id.as_str(),
        intent.created_at.as_str(),
        delivery.message_id.as_str(),
        delivery.outcome.as_str(),
        delivery.payload_digest.as_str(),
        delivery.delivered_at.as_str(),
        claim.claimed_at.as_str(),
        claim.origin_thread_id.as_str(),
        claim.message_id.as_str(),
        claim.delivery_outcome.as_str(),
        claim.payload_digest.as_str(),
    ];
    for (idx, field) in fields.iter().enumerate() {
        if idx > 0 {
            material.push(0);
        }
        material.extend_from_slice(field.as_bytes());
    }
    let binding_digest = compute_sha256_digest(&material);

    ClaimReceipt {
        version: CLAIM_RECEIPT_VERSION,
        run_id: run.run_id.clone(),
        task_id: run.task_id.clone(),
        origin_thread_id: run.origin_thread_id.clone(),
        origin_session_uuid: intent.origin_session_uuid.clone(),
        message_id: delivery.message_id.clone(),
        event_id: intent.event_id.clone(),
        delivery_outcome: delivery.outcome,
        payload_digest: delivery.payload_digest.clone(),
        claimed_at: claim.claimed_at.clone(),
        binding_digest,
    }
}

/// Starts a handoff run: reserves run exclusively, executes the simulated task once,
/// persists `result.json` and the W02 delivery, verifies both from disk, persists
/// `intent.json` before notifying only the bound origin once, and persists `receipt.json`.
///
/// Never auto-claims, never auto-reviews, and never calls `evaluate_persisted_artifact`.
pub fn start_handoff(
    base_path: &Path,
    host_ctx: &HostContext,
    options: HandoffStartOptions,
    host: &dyn NotificationHost,
) -> Result<HandoffStartReport, HandoffError> {
    let backend = W02ProtocolBackend;
    let mut clock = UtcClock::new();
    start_handoff_with_deps(base_path, host_ctx, options, &backend, &mut clock, host)
}

pub fn start_handoff_with_deps<B, C, H>(
    base_path: &Path,
    host_ctx: &HostContext,
    options: HandoffStartOptions,
    backend: &B,
    clock: &mut C,
    host: &H,
) -> Result<HandoffStartReport, HandoffError>
where
    B: ProtocolBackend,
    C: SimulationClock,
    H: NotificationHost + ?Sized,
{
    start_job(
        base_path,
        host_ctx,
        options.run_id,
        crate::development::Job::Simulation(options.scenario),
        backend,
        clock,
        host,
    )
}

pub(crate) fn start_job<B: ProtocolBackend, C: SimulationClock, H: NotificationHost + ?Sized>(
    base_path: &Path,
    host_ctx: &HostContext,
    run_id: Option<RunId>,
    job: crate::development::Job<'_>,
    backend: &B,
    clock: &mut C,
    host: &H,
) -> Result<HandoffStartReport, HandoffError> {
    host_ctx.validate()?;
    verify_base_path_safe(base_path)?;

    let run_id = match run_id {
        Some(id) => id,
        None => generate_unique_run_id()?,
    };
    let (task, input_digest) = job.binding();
    let task_id = TaskId::new(task)?;
    let origin_thread_id = host_ctx.origin_thread_id().clone();
    let message_id = MessageId::new(SIMULATED_MESSAGE_ID)?;

    // Stage 1: Exclusive W02 run reservation.
    let created_at = clock.next_timestamp()?;
    let run = backend.create_run(
        base_path,
        CreateRunInput {
            run_id: run_id.clone(),
            task_id: task_id.clone(),
            origin_thread_id: origin_thread_id.clone(),
            input_digest: input_digest.clone(),
            created_at,
        },
    )?;

    // Only the reservation winner may start independent observation and run the worker.
    let mut monitor_session: Option<MonitorSession> = None;
    let artifact = match job {
        #[cfg(test)]
        crate::development::Job::Live { prompt, worker } => {
            let result = worker(prompt);
            crate::development::artifact(&run, &message_id, prompt, result, clock.next_timestamp()?)
        }
        crate::development::Job::MonitoredLive {
            prompt,
            mut monitor,
            worker,
        } => {
            if let Some(on_created) = monitor.on_run_created.take() {
                on_created(base_path);
            }
            monitor_session = start_monitor_session_nonblocking(base_path, &run, monitor);
            if let Some(session) = monitor_session.as_ref() {
                session.advance_stage(MonitorStage::Executing);
            }
            let sink = monitor_session.as_ref().map(MonitorSession::sink);
            let result = worker(prompt, sink);
            crate::development::artifact(&run, &message_id, prompt, result, clock.next_timestamp()?)
        }
        crate::development::Job::MonitoredLiveDetailed {
            prompt,
            mut monitor,
            worker,
        } => {
            if let Some(on_created) = monitor.on_run_created.take() {
                on_created(base_path);
            }
            monitor_session = start_monitor_session_nonblocking(base_path, &run, monitor);
            if let Some(session) = monitor_session.as_ref() {
                session.advance_stage(MonitorStage::Executing);
            }
            let sink = monitor_session.as_ref().map(MonitorSession::sink);
            let result = worker(prompt, sink);
            crate::development::artifact_detailed(
                &run,
                &message_id,
                prompt,
                result,
                clock.next_timestamp()?,
            )
        }
        crate::development::Job::Simulation(scenario) => execute_simulated_task(
            scenario,
            &run.run_id,
            &run.task_id,
            &run.origin_thread_id,
            &message_id,
            &run.input_digest,
            clock.next_timestamp()?,
        ),
    };
    if let Some(session) = monitor_session.as_ref() {
        session.advance_stage(MonitorStage::RecordingDelivery);
    }
    let delivery_outcome = artifact.outcome;
    let payload_digest = write_artifact_exclusive(base_path, &artifact)?;

    // Stage 3: Record final W02 delivery.
    let delivered_at = clock.next_timestamp()?;
    let delivery_receipt = backend.record_delivery(
        base_path,
        RecordDeliveryInput {
            run_id: run.run_id.clone(),
            task_id: run.task_id.clone(),
            origin_thread_id: run.origin_thread_id.clone(),
            input_digest: run.input_digest.clone(),
            message_id: message_id.clone(),
            outcome: delivery_outcome,
            payload_digest: payload_digest.clone(),
            delivered_at,
        },
    )?;
    if delivery_receipt.status != DeliveryStatus::Recorded {
        return Err(HandoffError::RecordVerificationFailed {
            stage: "delivery",
            message: "expected newly recorded delivery for fresh handoff run".to_string(),
        });
    }

    // Stage 4: Re-verify persisted delivery and artifact from disk before notification.
    let expected_pre_claim = expected_pre_claim_state(delivery_outcome);
    let _ = verify_expected_state(base_path, backend, &run_id, expected_pre_claim)?;
    let persisted_run: RunRecord = read_strict_protocol_record(base_path, &run_id, RUN_FILE)?;
    persisted_run.validate(&run_id)?;
    let persisted_delivery: DeliveryRecord =
        read_strict_protocol_record(base_path, &run_id, DELIVERY_FILE)?;
    verify_handoff_core_bindings(&persisted_run, &persisted_delivery, host_ctx)?;
    let (_verified_artifact, verified_digest) =
        load_strict_verified_artifact(base_path, &persisted_run, &persisted_delivery)?;
    if verified_digest != payload_digest {
        return Err(HandoffError::RecordVerificationFailed {
            stage: "delivery",
            message: "persisted artifact digest does not match recorded delivery digest"
                .to_string(),
        });
    }

    // Stage 5: Persist intent.json exclusively before notifying bound origin once, then receipt.json.
    if let Some(session) = monitor_session.as_ref() {
        session.advance_stage(MonitorStage::Notifying);
    }
    let dispatch = dispatch_initial_handoff_notification_with_deps(
        base_path, host_ctx, &run_id, backend, clock, host,
    )?;

    if let Some(mut session) = monitor_session {
        let terminal = match persisted_delivery.outcome {
            DeliveryOutcome::Success => MonitorStage::FinishedSuccess,
            DeliveryOutcome::Failure => MonitorStage::FinishedFailure,
        };
        session.finish(terminal);
    }

    Ok(HandoffStartReport {
        run_id: persisted_run.run_id,
        task_id: persisted_run.task_id,
        origin_thread_id: persisted_run.origin_thread_id,
        origin_session_uuid: host_ctx.session_uuid().clone(),
        message_id: persisted_delivery.message_id,
        input_digest: persisted_run.input_digest,
        payload_digest: persisted_delivery.payload_digest,
        delivery_outcome: persisted_delivery.outcome,
        intent: dispatch.intent,
        receipt: dispatch.receipt,
        notification_dispatched: dispatch.dispatched_now,
        status: dispatch.status,
    })
}

fn start_monitor_session_nonblocking(
    base_path: &Path,
    run: &RunRecord,
    monitor: crate::development::MonitorLaunchSpec,
) -> Option<MonitorSession> {
    let meta = MonitorMeta::new(
        run.run_id.clone(),
        &monitor.mode,
        monitor.orchestrator,
        monitor.executor,
        monitor.workspace_label,
        monitor.allowed.as_deref(),
        monitor.timeout_secs,
        run.created_at.clone(),
    )
    .with_task_metadata(monitor.task_code, monitor.task_title);
    if monitor.session_config.is_some() || monitor.session_hooks.is_some() {
        let mut cfg = monitor.session_config.unwrap_or_default();
        if cfg.line_parser.is_none() {
            cfg.line_parser = monitor.line_parser;
        }
        let hooks = monitor.session_hooks.unwrap_or_default();
        MonitorSession::start_with_hooks(base_path, meta, cfg, hooks)
    } else {
        MonitorSession::start(base_path, meta, monitor.line_parser)
    }
}

/// Idempotently verifies an existing bound `intent.json` and returns persisted notification state
/// without resending to the host.
///
/// Initial intent creation and host dispatch are reserved for `start_handoff*` so an interrupted
/// pre-intent run can never be bound to a foreign session UUID and deleted intent records cannot
/// be replayed. Missing `receipt.json` is reported as `NotificationReceiptState::MissingUnknown`
/// without triggering a resend.
pub fn dispatch_handoff_notification(
    base_path: &Path,
    host_ctx: &HostContext,
    run_id: &RunId,
    host: &dyn NotificationHost,
) -> Result<NotificationDispatchReport, HandoffError> {
    let backend = W02ProtocolBackend;
    let mut clock = UtcClock::new();
    dispatch_handoff_notification_with_deps(base_path, host_ctx, run_id, &backend, &mut clock, host)
}

pub fn dispatch_handoff_notification_with_deps<B, C, H>(
    base_path: &Path,
    host_ctx: &HostContext,
    run_id: &RunId,
    backend: &B,
    _clock: &mut C,
    _host: &H,
) -> Result<NotificationDispatchReport, HandoffError>
where
    B: ProtocolBackend,
    C: SimulationClock,
    H: NotificationHost + ?Sized,
{
    host_ctx.validate()?;
    verify_base_path_safe(base_path)?;

    let run: RunRecord = read_strict_protocol_record(base_path, run_id, RUN_FILE)?;
    run.validate(run_id)?;
    let delivery: DeliveryRecord = read_strict_protocol_record(base_path, run_id, DELIVERY_FILE)?;
    verify_handoff_core_bindings(&run, &delivery, host_ctx)?;
    let _ = load_strict_verified_artifact(base_path, &run, &delivery)?;

    let (existing_intent, existing_receipt) =
        verify_loaded_intent_and_receipt_for_dispatch(base_path, &run, &delivery, host_ctx)?;
    let status = verify_non_inconsistent_status(base_path, backend, run_id)?;
    Ok(NotificationDispatchReport {
        intent: existing_intent,
        receipt: existing_receipt,
        dispatched_now: false,
        status,
    })
}

/// Private initial dispatch seam used exclusively by `start_handoff_with_deps`.
///
/// Enforces idempotence via exclusive creation of `.pairtern/notifications/<run_id>/intent.json`
/// and fails closed on any unexpected `receipt.json` collision without overwriting or resending.
fn dispatch_initial_handoff_notification_with_deps<B, C, H>(
    base_path: &Path,
    host_ctx: &HostContext,
    run_id: &RunId,
    backend: &B,
    clock: &mut C,
    host: &H,
) -> Result<NotificationDispatchReport, HandoffError>
where
    B: ProtocolBackend,
    C: SimulationClock,
    H: NotificationHost + ?Sized,
{
    host_ctx.validate()?;
    verify_base_path_safe(base_path)?;

    let run: RunRecord = read_strict_protocol_record(base_path, run_id, RUN_FILE)?;
    run.validate(run_id)?;
    let delivery: DeliveryRecord = read_strict_protocol_record(base_path, run_id, DELIVERY_FILE)?;
    verify_handoff_core_bindings(&run, &delivery, host_ctx)?;
    let _ = load_strict_verified_artifact(base_path, &run, &delivery)?;

    let status = verify_non_inconsistent_status(base_path, backend, run_id)?;

    // Fast path: if intent.json already exists, validate and return without resending.
    if let Some(loaded) = load_notification_records(base_path, run_id)? {
        verify_loaded_notification_records(&loaded, &run, &delivery, host_ctx)?;
        if let Some(conflict) = loaded.receipt_conflict {
            return Err(HandoffError::RecordVerificationFailed {
                stage: "notification_receipt",
                message: format!(
                    "persisted {RECEIPT_CONFLICT_FILE} records {RECEIPT_FILE} collision for observed host dispatch outcome '{}'",
                    conflict.observed_status
                ),
            });
        }
        let receipt_state = match loaded.receipt {
            Some(r) => NotificationReceiptState::Recorded(r),
            None => NotificationReceiptState::MissingUnknown,
        };
        return Ok(NotificationDispatchReport {
            intent: loaded.intent,
            receipt: receipt_state,
            dispatched_now: false,
            status,
        });
    }

    // Creating a new intent is only valid while awaiting claim.
    let expected_pre_claim = expected_pre_claim_state(delivery.outcome);
    if status.state != expected_pre_claim {
        return Err(HandoffError::InvalidRunState {
            run_id: run_id.to_string(),
            expected: expected_pre_claim.to_string(),
            actual: status.state,
            issues: status.issues,
        });
    }

    let intent_created_at = clock.next_timestamp()?;
    let intent = NotificationIntentRecord::new(&run, &delivery, host_ctx, intent_created_at)?;

    // Persist intent.json exclusively BEFORE notifying the host.
    match write_notification_intent_exclusive(base_path, &intent)? {
        ExclusiveWriteOutcome::AlreadyExists => {
            let (existing_intent, existing_receipt) =
                verify_loaded_intent_and_receipt(base_path, &run, &delivery, host_ctx)?;
            let latest_status = verify_non_inconsistent_status(base_path, backend, run_id)?;
            Ok(NotificationDispatchReport {
                intent: existing_intent,
                receipt: existing_receipt,
                dispatched_now: false,
                status: latest_status,
            })
        }
        ExclusiveWriteOutcome::Created => {
            // Confirm durably readable intent on disk and absence of pre-existing receipt before notifying.
            let (persisted_intent, pre_notify_receipt) =
                verify_loaded_intent_and_receipt(base_path, &run, &delivery, host_ctx)?;
            if persisted_intent != intent {
                return Err(HandoffError::RecordVerificationFailed {
                    stage: "notification_intent",
                    message: format!(
                        "persisted {INTENT_FILE} does not match written notification intent"
                    ),
                });
            }
            if pre_notify_receipt != NotificationReceiptState::MissingUnknown {
                return Err(HandoffError::RecordVerificationFailed {
                    stage: "notification_receipt",
                    message: format!(
                        "unexpected existing {RECEIPT_FILE} present before host notification"
                    ),
                });
            }

            let event = persisted_intent.to_event();
            let dispatch_result = host.notify_origin(host_ctx, &event);

            let recorded_at = clock.next_timestamp()?;
            let receipt = NotificationReceiptRecord::from_dispatch_result(
                &persisted_intent,
                &dispatch_result,
                recorded_at,
            );
            let final_receipt = match write_notification_receipt_exclusive(base_path, &receipt)? {
                ExclusiveWriteOutcome::Created => {
                    let (_, loaded_receipt) =
                        verify_loaded_intent_and_receipt(base_path, &run, &delivery, host_ctx)?;
                    match loaded_receipt {
                        NotificationReceiptState::Recorded(persisted) => {
                            if persisted != receipt {
                                return Err(HandoffError::RecordVerificationFailed {
                                    stage: "notification_receipt",
                                    message: format!(
                                        "persisted {RECEIPT_FILE} does not match written notification receipt"
                                    ),
                                });
                            }
                            NotificationReceiptState::Recorded(persisted)
                        }
                        NotificationReceiptState::MissingUnknown => {
                            return Err(HandoffError::RecordVerificationFailed {
                                stage: "notification_receipt",
                                message: format!(
                                    "{RECEIPT_FILE} disappeared immediately after exclusive creation"
                                ),
                            });
                        }
                    }
                }
                ExclusiveWriteOutcome::AlreadyExists => {
                    let colliding_digest =
                        read_existing_receipt_digest(base_path, &persisted_intent.run_id)?;
                    let conflict = NotificationReceiptConflictRecord::new(
                        &persisted_intent,
                        &receipt,
                        colliding_digest,
                    )?;
                    match write_notification_receipt_conflict_exclusive(base_path, &conflict)? {
                        ExclusiveWriteOutcome::Created => {
                            match read_notification_receipt_conflict(base_path, run_id)? {
                                Some(persisted_conflict) if persisted_conflict == conflict => {}
                                _ => {
                                    return Err(HandoffError::RecordVerificationFailed {
                                        stage: "notification_receipt",
                                        message: format!(
                                            "failed to verify persisted {RECEIPT_CONFLICT_FILE} after {RECEIPT_FILE} collision"
                                        ),
                                    });
                                }
                            }
                        }
                        ExclusiveWriteOutcome::AlreadyExists => {
                            return Err(HandoffError::RecordVerificationFailed {
                                stage: "notification_receipt",
                                message: format!(
                                    "unexpected {RECEIPT_CONFLICT_FILE} collision while recording {RECEIPT_FILE} conflict"
                                ),
                            });
                        }
                    }
                    return Err(HandoffError::RecordVerificationFailed {
                        stage: "notification_receipt",
                        message: format!(
                            "unexpected {RECEIPT_FILE} collision while recording host dispatch outcome '{}'",
                            receipt.status
                        ),
                    });
                }
            };

            let latest_status = verify_non_inconsistent_status(base_path, backend, run_id)?;
            Ok(NotificationDispatchReport {
                intent: persisted_intent,
                receipt: final_receipt,
                dispatched_now: true,
                status: latest_status,
            })
        }
    }
}

/// Read-only inspection of persisted handoff notification state for the bound origin.
///
/// Missing `receipt.json` is reported as `NotificationReceiptState::MissingUnknown`
/// and never triggers a resend.
pub fn inspect_handoff_notification(
    base_path: &Path,
    host_ctx: &HostContext,
    run_id: &RunId,
) -> Result<NotificationInspection, HandoffError> {
    let backend = W02ProtocolBackend;
    inspect_handoff_notification_with_deps(base_path, host_ctx, run_id, &backend)
}

pub fn inspect_handoff_notification_with_deps<B: ProtocolBackend>(
    base_path: &Path,
    host_ctx: &HostContext,
    run_id: &RunId,
    backend: &B,
) -> Result<NotificationInspection, HandoffError> {
    host_ctx.validate()?;
    verify_base_path_safe(base_path)?;

    let run: RunRecord = read_strict_protocol_record(base_path, run_id, RUN_FILE)?;
    run.validate(run_id)?;
    let delivery: DeliveryRecord = read_strict_protocol_record(base_path, run_id, DELIVERY_FILE)?;
    verify_handoff_core_bindings(&run, &delivery, host_ctx)?;
    let _ = load_strict_verified_artifact(base_path, &run, &delivery)?;

    let (intent, receipt) = verify_loaded_intent_and_receipt(base_path, &run, &delivery, host_ctx)?;
    let status = verify_non_inconsistent_status(base_path, backend, run_id)?;
    Ok(NotificationInspection {
        intent,
        receipt,
        status,
    })
}

/// Exclusively claims a delivered handoff run for the bound origin.
///
/// Only the first successful exclusive W02 claim returns a `ClaimReceipt` and permission
/// to inspect untrusted evidence and submit a resolution. Duplicate, concurrent, or late
/// claims fail closed without returning actionable evidence.
pub fn claim_handoff(
    base_path: &Path,
    host_ctx: &HostContext,
    run_id: &RunId,
) -> Result<HandoffClaimGrant, HandoffError> {
    let backend = W02ProtocolBackend;
    let mut clock = UtcClock::new();
    claim_handoff_with_deps(base_path, host_ctx, run_id, &backend, &mut clock)
}

pub fn claim_handoff_with_deps<B, C>(
    base_path: &Path,
    host_ctx: &HostContext,
    run_id: &RunId,
    backend: &B,
    clock: &mut C,
) -> Result<HandoffClaimGrant, HandoffError>
where
    B: ProtocolBackend,
    C: SimulationClock,
{
    host_ctx.validate()?;
    verify_base_path_safe(base_path)?;

    let run: RunRecord = read_strict_protocol_record(base_path, run_id, RUN_FILE)?;
    run.validate(run_id)?;
    let delivery: DeliveryRecord = read_strict_protocol_record(base_path, run_id, DELIVERY_FILE)?;
    verify_handoff_core_bindings(&run, &delivery, host_ctx)?;

    // Require verified handoff intent (blocks ordinary W03 simulations and wrong UUID/origin).
    let (intent, notification_receipt) =
        verify_loaded_intent_and_receipt(base_path, &run, &delivery, host_ctx)?;

    // Re-verify persisted artifact digest and bindings before claiming.
    let _ = load_strict_verified_artifact(base_path, &run, &delivery)?;

    let pre_status = inspect_pre_claim_status(base_path, &run, &delivery)?;
    if !pre_status.issues.is_empty() || pre_status.state == RunState::Inconsistent {
        return Err(HandoffError::InvalidRunState {
            run_id: run_id.to_string(),
            expected: expected_pre_claim_state(delivery.outcome).to_string(),
            actual: pre_status.state,
            issues: pre_status.issues,
        });
    }
    match pre_status.state {
        RunState::AwaitingReview if delivery.outcome == DeliveryOutcome::Success => {}
        RunState::AwaitingExplanation if delivery.outcome == DeliveryOutcome::Failure => {}
        RunState::ReviewClaimed | RunState::ExplanationClaimed => {
            return Err(HandoffError::Protocol(ProtocolError::AlreadyClaimed {
                run_id: run.run_id.to_string(),
                message_id: delivery.message_id.to_string(),
            }));
        }
        RunState::AckPending | RunState::Completed => {
            return Err(HandoffError::AlreadyResolved {
                run_id: run.run_id.to_string(),
                state: pre_status.state,
            });
        }
        other => {
            return Err(HandoffError::InvalidRunState {
                run_id: run.run_id.to_string(),
                expected: expected_pre_claim_state(delivery.outcome).to_string(),
                actual: other,
                issues: pre_status.issues,
            });
        }
    }

    let claimed_at = clock.next_timestamp()?;
    let expected_claim = ClaimRecord {
        version: PROTOCOL_VERSION,
        run_id: run.run_id.clone(),
        task_id: run.task_id.clone(),
        origin_thread_id: host_ctx.origin_thread_id().clone(),
        message_id: delivery.message_id.clone(),
        delivery_outcome: delivery.outcome,
        payload_digest: delivery.payload_digest.clone(),
        claimed_at: claimed_at.clone(),
    };

    let returned_claim = backend.claim_delivery(
        base_path,
        ClaimDeliveryInput {
            run_id: expected_claim.run_id.clone(),
            task_id: expected_claim.task_id.clone(),
            origin_thread_id: expected_claim.origin_thread_id.clone(),
            message_id: expected_claim.message_id.clone(),
            delivery_outcome: expected_claim.delivery_outcome,
            payload_digest: expected_claim.payload_digest.clone(),
            claimed_at,
        },
    )?;
    if returned_claim != expected_claim {
        return Err(HandoffError::RecordVerificationFailed {
            stage: "claim",
            message: "claim_delivery return value does not match expected claim record".to_string(),
        });
    }

    let persisted_claim: ClaimRecord = read_strict_protocol_record(base_path, run_id, CLAIM_FILE)?;
    persisted_claim.validate_against(&run, &delivery)?;
    if persisted_claim != expected_claim {
        return Err(HandoffError::RecordVerificationFailed {
            stage: "claim",
            message: "persisted claim.json does not match expected claim record".to_string(),
        });
    }

    let run_dir_after = resolve_existing_run_dir(base_path, run_id)?;
    let post_scan = scan_run_dir_strict(&run_dir_after)?;
    let mut post_issues = post_scan.issues;
    if post_scan.run.is_none() {
        post_issues.push("missing required run.json after claim".to_string());
    }
    if post_scan.delivery.is_none() {
        post_issues.push("missing required delivery.json after claim".to_string());
    }
    if post_scan.claim.is_none() {
        post_issues.push("missing required claim.json after claim".to_string());
    }
    if post_scan.resolution.is_some() || post_scan.ack.is_some() {
        post_issues.push(
            "unexpected resolution.json or ack.json present immediately after claim".to_string(),
        );
    }
    if !post_issues.is_empty() {
        return Err(HandoffError::InvalidRunState {
            run_id: run_id.to_string(),
            expected: expected_claimed_state(delivery.outcome).to_string(),
            actual: RunState::Inconsistent,
            issues: post_issues,
        });
    }
    let status = build_claimed_run_status(&run, &delivery, &persisted_claim);
    let claim_receipt = compute_claim_receipt(&run, &delivery, &intent, &persisted_claim);

    Ok(HandoffClaimGrant {
        claim: persisted_claim,
        claim_receipt,
        notification_receipt,
        status,
    })
}

/// Loads verified delivery evidence as untrusted data for independent external review.
///
/// Stateless across separate process invocations: re-verifies all on-disk records,
/// artifact digest, host identity, and claim-bound receipt on every call.
pub fn load_review_evidence(
    base_path: &Path,
    host_ctx: &HostContext,
    claim_receipt: &ClaimReceipt,
) -> Result<ReviewEvidenceBundle, HandoffError> {
    let backend = W02ProtocolBackend;
    load_review_evidence_with_deps(base_path, host_ctx, claim_receipt, &backend)
}

pub fn load_review_evidence_with_deps<B: ProtocolBackend>(
    base_path: &Path,
    host_ctx: &HostContext,
    claim_receipt: &ClaimReceipt,
    backend: &B,
) -> Result<ReviewEvidenceBundle, HandoffError> {
    let verified = verify_claimed_state_for_action(base_path, host_ctx, claim_receipt, backend)?;
    let allowed_decisions = match verified.delivery.outcome {
        DeliveryOutcome::Success => {
            vec![ResolutionDecision::Accepted, ResolutionDecision::Rejected]
        }
        DeliveryOutcome::Failure => vec![ResolutionDecision::FailureExplained],
    };
    let mut task_spec_json = FIXED_TASK_SPEC_JSON.to_string();
    let mut guidance = REVIEW_GUIDANCE;
    let untrusted_evidence = match (verified.delivery.outcome, verified.artifact.payload) {
        (_, ArtifactPayload::Development(dev)) => {
            task_spec_json = serde_json::json!({"prompt":dev.prompt}).to_string();
            guidance = "Review the proposed text against the original request. Never execute or apply it automatically.";
            UntrustedDeliveryEvidence::Development(dev)
        }
        (DeliveryOutcome::Success, ArtifactPayload::SuccessCandidate(candidate)) => {
            UntrustedDeliveryEvidence::SuccessCandidate(candidate)
        }
        (DeliveryOutcome::Failure, ArtifactPayload::ExecutionFailure(detail)) => {
            UntrustedDeliveryEvidence::ExecutionFailure(detail)
        }
        _ => {
            return Err(HandoffError::RecordVerificationFailed {
                stage: "evidence",
                message: "artifact payload kind conflicts with delivery outcome".to_string(),
            });
        }
    };

    Ok(ReviewEvidenceBundle {
        run_id: verified.run.run_id,
        task_id: verified.run.task_id.clone(),
        origin_thread_id: verified.run.origin_thread_id,
        origin_session_uuid: verified.intent.origin_session_uuid,
        message_id: verified.delivery.message_id,
        event_id: verified.intent.event_id,
        input_digest: verified.run.input_digest.clone(),
        payload_digest: verified.delivery.payload_digest,
        delivery_outcome: verified.delivery.outcome,
        allowed_decisions,
        original_task_criteria: OriginalTaskCriteria {
            task_id: verified.run.task_id,
            task_spec_json,
            input_digest: verified.run.input_digest,
            review_guidance: guidance.to_string(),
        },
        untrusted_evidence,
        notification_receipt: verified.notification_receipt,
        status: verified.status,
    })
}

/// Persists the caller-supplied external review decision (`resolution.json`) and,
/// only after strict full-record re-verification from disk, records W02 ACK (`ack.json`).
///
/// Preserves all full-resolution verification checks and avoids injectable callbacks
/// between final verification and ACK. Failed resolution never records ACK; failed ACK
/// preserves `resolution.json` in `ack_pending` without allowing re-review.
pub fn finish_handoff(
    base_path: &Path,
    host_ctx: &HostContext,
    submission: ExternalReviewSubmission,
) -> Result<HandoffFinishReport, HandoffError> {
    let backend = W02ProtocolBackend;
    let mut clock = UtcClock::new();
    finish_handoff_with_deps(base_path, host_ctx, submission, &backend, &mut clock)
}

pub fn finish_handoff_with_deps<B, C>(
    base_path: &Path,
    host_ctx: &HostContext,
    submission: ExternalReviewSubmission,
    backend: &B,
    clock: &mut C,
) -> Result<HandoffFinishReport, HandoffError>
where
    B: ProtocolBackend,
    C: SimulationClock,
{
    let verified =
        verify_claimed_state_for_action(base_path, host_ctx, &submission.claim_receipt, backend)?;

    if !submission
        .decision
        .is_valid_for_outcome(verified.delivery.outcome)
    {
        return Err(HandoffError::InvalidDecisionForOutcome {
            outcome: verified.delivery.outcome,
            decision: submission.decision,
        });
    }
    if submission.reason.as_str().trim().is_empty()
        || submission.evidence.as_str().trim().is_empty()
    {
        return Err(HandoffError::Protocol(ProtocolError::InvalidField {
            field: "resolution",
            reason: "reason and evidence must be non-empty".to_string(),
        }));
    }

    // Freeze the entire expected ResolutionRecord from verified disk state and caller input.
    let resolved_at = clock.next_timestamp()?;
    let expected_resolution = ResolutionRecord {
        version: PROTOCOL_VERSION,
        run_id: verified.run.run_id.clone(),
        task_id: verified.run.task_id.clone(),
        origin_thread_id: verified.run.origin_thread_id.clone(),
        message_id: verified.delivery.message_id.clone(),
        delivery_outcome: verified.delivery.outcome,
        payload_digest: verified.delivery.payload_digest.clone(),
        decision: submission.decision,
        reason: submission.reason.clone(),
        evidence: submission.evidence.clone(),
        resolved_at,
    };

    let returned_resolution = backend.record_resolution(
        base_path,
        RecordResolutionInput {
            run_id: expected_resolution.run_id.clone(),
            task_id: expected_resolution.task_id.clone(),
            origin_thread_id: expected_resolution.origin_thread_id.clone(),
            message_id: expected_resolution.message_id.clone(),
            delivery_outcome: expected_resolution.delivery_outcome,
            payload_digest: expected_resolution.payload_digest.clone(),
            decision: expected_resolution.decision,
            reason: expected_resolution.reason.clone(),
            evidence: expected_resolution.evidence.clone(),
            resolved_at: expected_resolution.resolved_at.clone(),
        },
    )?;
    verify_resolution_matches(
        "record_resolution return value",
        &expected_resolution,
        &returned_resolution,
    )?;

    // Obtain ACK timestamp BEFORE final verification so no injectable callback runs
    // between verifying the persisted records and committing ACK.
    let acknowledged_at = clock.next_timestamp()?;

    let run_id = &expected_resolution.run_id;
    let _ = verify_expected_state(base_path, backend, run_id, RunState::AckPending)?;
    let fresh_run: RunRecord = read_strict_protocol_record(base_path, run_id, RUN_FILE)?;
    fresh_run.validate(run_id)?;
    let fresh_delivery: DeliveryRecord =
        read_strict_protocol_record(base_path, run_id, DELIVERY_FILE)?;
    verify_handoff_core_bindings(&fresh_run, &fresh_delivery, host_ctx)?;
    let fresh_claim: ClaimRecord = read_strict_protocol_record(base_path, run_id, CLAIM_FILE)?;
    fresh_claim.validate_against(&fresh_run, &fresh_delivery)?;
    if host_ctx.origin_thread_id() != &fresh_claim.origin_thread_id {
        return Err(HandoffError::WrongOriginThread {
            expected: fresh_claim.origin_thread_id.to_string(),
            actual: host_ctx.origin_thread_id().to_string(),
        });
    }
    let (fresh_intent, _) =
        verify_loaded_intent_and_receipt(base_path, &fresh_run, &fresh_delivery, host_ctx)?;
    let fresh_expected_receipt =
        compute_claim_receipt(&fresh_run, &fresh_delivery, &fresh_intent, &fresh_claim);
    verify_claim_receipt(&fresh_expected_receipt, &submission.claim_receipt)?;

    let fresh_resolution: ResolutionRecord =
        read_strict_protocol_record(base_path, run_id, RESOLUTION_FILE)?;
    fresh_resolution.validate_against(&fresh_run, &fresh_delivery, &fresh_claim)?;
    verify_resolution_matches(
        "persisted resolution.json",
        &expected_resolution,
        &fresh_resolution,
    )?;

    let (_fresh_artifact, fresh_artifact_digest) =
        load_strict_verified_artifact(base_path, &fresh_run, &fresh_delivery)?;
    if fresh_artifact_digest != fresh_resolution.payload_digest {
        return Err(HandoffError::Simulation(
            SimulationError::ArtifactTampered {
                expected_digest: fresh_resolution.payload_digest.to_string(),
                actual_digest: fresh_artifact_digest.to_string(),
            },
        ));
    }

    let expected_ack = AckRecord {
        version: PROTOCOL_VERSION,
        run_id: fresh_run.run_id.clone(),
        task_id: fresh_run.task_id.clone(),
        origin_thread_id: fresh_run.origin_thread_id.clone(),
        message_id: fresh_delivery.message_id.clone(),
        payload_digest: fresh_delivery.payload_digest.clone(),
        resolution_decision: fresh_resolution.decision,
        resolved_at: fresh_resolution.resolved_at.clone(),
        acknowledged_at: acknowledged_at.clone(),
    };

    // Final commit: record ACK immediately after strict verification without intervening callbacks.
    let returned_ack = backend.record_ack(
        base_path,
        RecordAckInput {
            run_id: expected_ack.run_id.clone(),
            task_id: expected_ack.task_id.clone(),
            origin_thread_id: expected_ack.origin_thread_id.clone(),
            message_id: expected_ack.message_id.clone(),
            payload_digest: expected_ack.payload_digest.clone(),
            resolution_decision: expected_ack.resolution_decision,
            resolved_at: expected_ack.resolved_at.clone(),
            acknowledged_at,
        },
    )?;
    if returned_ack != expected_ack {
        return Err(HandoffError::RecordVerificationFailed {
            stage: "ack",
            message: "record_ack return value does not match expected ack record".to_string(),
        });
    }

    let persisted_ack: AckRecord = read_strict_protocol_record(base_path, run_id, ACK_FILE)?;
    persisted_ack.validate_against(&fresh_run, &fresh_delivery, &fresh_claim, &fresh_resolution)?;
    if persisted_ack != expected_ack {
        return Err(HandoffError::RecordVerificationFailed {
            stage: "ack",
            message: "persisted ack.json does not match expected ack record".to_string(),
        });
    }
    let status = verify_expected_state(base_path, backend, run_id, RunState::Completed)?;

    Ok(HandoffFinishReport {
        run_id: fresh_run.run_id,
        task_id: fresh_run.task_id,
        origin_thread_id: fresh_run.origin_thread_id,
        origin_session_uuid: fresh_intent.origin_session_uuid,
        message_id: fresh_delivery.message_id,
        event_id: fresh_intent.event_id,
        payload_digest: fresh_delivery.payload_digest,
        delivery_outcome: fresh_delivery.outcome,
        resolution: fresh_resolution,
        ack: persisted_ack,
        status,
    })
}

struct VerifiedClaimedContext {
    run: RunRecord,
    delivery: DeliveryRecord,
    intent: NotificationIntentRecord,
    notification_receipt: NotificationReceiptState,
    artifact: DeliveryArtifact,
    status: RunStatus,
}

fn verify_claimed_state_for_action<B: ProtocolBackend>(
    base_path: &Path,
    host_ctx: &HostContext,
    claim_receipt: &ClaimReceipt,
    backend: &B,
) -> Result<VerifiedClaimedContext, HandoffError> {
    host_ctx.validate()?;
    verify_base_path_safe(base_path)?;

    if claim_receipt.version != CLAIM_RECEIPT_VERSION {
        return Err(HandoffError::ClaimReceiptMismatch {
            field: "version",
            expected: CLAIM_RECEIPT_VERSION.to_string(),
            actual: claim_receipt.version.to_string(),
        });
    }

    let run_id = &claim_receipt.run_id;
    let run: RunRecord = read_strict_protocol_record(base_path, run_id, RUN_FILE)?;
    run.validate(run_id)?;
    let delivery: DeliveryRecord = read_strict_protocol_record(base_path, run_id, DELIVERY_FILE)?;
    verify_handoff_core_bindings(&run, &delivery, host_ctx)?;

    let (intent, notification_receipt) =
        verify_loaded_intent_and_receipt(base_path, &run, &delivery, host_ctx)?;

    let status = backend.query_status(base_path, run_id)?;
    let expected_claimed = expected_claimed_state(delivery.outcome);
    if !status.issues.is_empty() || status.state == RunState::Inconsistent {
        return Err(HandoffError::InvalidRunState {
            run_id: run_id.to_string(),
            expected: expected_claimed.to_string(),
            actual: status.state,
            issues: status.issues,
        });
    }
    if matches!(status.state, RunState::AckPending | RunState::Completed) {
        return Err(HandoffError::AlreadyResolved {
            run_id: run_id.to_string(),
            state: status.state,
        });
    }
    if status.state != expected_claimed {
        return Err(HandoffError::InvalidRunState {
            run_id: run_id.to_string(),
            expected: expected_claimed.to_string(),
            actual: status.state,
            issues: status.issues,
        });
    }

    let claim: ClaimRecord = read_strict_protocol_record(base_path, run_id, CLAIM_FILE)?;
    claim.validate_against(&run, &delivery)?;
    if host_ctx.origin_thread_id() != &claim.origin_thread_id {
        return Err(HandoffError::WrongOriginThread {
            expected: claim.origin_thread_id.to_string(),
            actual: host_ctx.origin_thread_id().to_string(),
        });
    }

    let expected_receipt = compute_claim_receipt(&run, &delivery, &intent, &claim);
    verify_claim_receipt(&expected_receipt, claim_receipt)?;

    let (artifact, _digest) = load_strict_verified_artifact(base_path, &run, &delivery)?;

    Ok(VerifiedClaimedContext {
        run,
        delivery,
        intent,
        notification_receipt,
        artifact,
        status,
    })
}

fn verify_handoff_core_bindings(
    run: &RunRecord,
    delivery: &DeliveryRecord,
    host_ctx: &HostContext,
) -> Result<(), HandoffError> {
    host_ctx.validate()?;
    if run.origin_thread_id.as_str() == SIMULATED_ORIGIN_THREAD_ID {
        return Err(HandoffError::SimulatedOriginNotAllowed);
    }
    if run.task_id.as_str() != SIMULATED_TASK_ID && run.task_id.as_str() != crate::development::TASK
    {
        return Err(HandoffError::Protocol(ProtocolError::BindingMismatch {
            field: "task_id",
            expected: SIMULATED_TASK_ID.to_string(),
            actual: run.task_id.to_string(),
        }));
    }
    let expected_input_digest = fixed_task_input_digest();
    if run.task_id.as_str() == SIMULATED_TASK_ID && run.input_digest != expected_input_digest {
        return Err(HandoffError::Protocol(ProtocolError::BindingMismatch {
            field: "input_digest",
            expected: expected_input_digest.to_string(),
            actual: run.input_digest.to_string(),
        }));
    }
    delivery.validate_against(run)?;
    if !is_valid_sha256_digest(&delivery.payload_digest) {
        return Err(HandoffError::RecordVerificationFailed {
            stage: "delivery",
            message: "delivery payload_digest is not a valid lowercase sha256 digest".to_string(),
        });
    }
    if host_ctx.origin_thread_id() != &run.origin_thread_id {
        return Err(HandoffError::WrongOriginThread {
            expected: run.origin_thread_id.to_string(),
            actual: host_ctx.origin_thread_id().to_string(),
        });
    }
    Ok(())
}

fn verify_loaded_intent_and_receipt(
    base_path: &Path,
    run: &RunRecord,
    delivery: &DeliveryRecord,
    host_ctx: &HostContext,
) -> Result<(NotificationIntentRecord, NotificationReceiptState), HandoffError> {
    let Some(loaded) = load_notification_records(base_path, &run.run_id)? else {
        return Err(HandoffError::MissingHandoffIntent {
            run_id: run.run_id.to_string(),
        });
    };
    verify_loaded_notification_records(&loaded, run, delivery, host_ctx)?;
    if let Some(conflict) = loaded.receipt_conflict {
        return Err(HandoffError::RecordVerificationFailed {
            stage: "notification_receipt",
            message: format!(
                "persisted {RECEIPT_CONFLICT_FILE} records {RECEIPT_FILE} collision for observed host dispatch outcome '{}'",
                conflict.observed_status
            ),
        });
    }
    let receipt_state = match loaded.receipt {
        Some(record) => NotificationReceiptState::Recorded(record),
        None => NotificationReceiptState::MissingUnknown,
    };
    Ok((loaded.intent, receipt_state))
}

fn verify_loaded_intent_and_receipt_for_dispatch(
    base_path: &Path,
    run: &RunRecord,
    delivery: &DeliveryRecord,
    host_ctx: &HostContext,
) -> Result<(NotificationIntentRecord, NotificationReceiptState), HandoffError> {
    let Some(loaded) = load_notification_records(base_path, &run.run_id)? else {
        return Err(HandoffError::MissingHandoffIntent {
            run_id: run.run_id.to_string(),
        });
    };
    verify_loaded_notification_records(&loaded, run, delivery, host_ctx)?;
    let receipt_state = if loaded.receipt_conflict.is_some() {
        NotificationReceiptState::MissingUnknown
    } else {
        match loaded.receipt {
            Some(record) => NotificationReceiptState::Recorded(record),
            None => NotificationReceiptState::MissingUnknown,
        }
    };
    Ok((loaded.intent, receipt_state))
}

fn verify_loaded_notification_records(
    loaded: &LoadedNotificationRecords,
    run: &RunRecord,
    delivery: &DeliveryRecord,
    host_ctx: &HostContext,
) -> Result<(), HandoffError> {
    loaded.intent.validate_against(run, delivery)?;
    if host_ctx.origin_thread_id() != &loaded.intent.origin_thread_id {
        return Err(HandoffError::WrongOriginThread {
            expected: loaded.intent.origin_thread_id.to_string(),
            actual: host_ctx.origin_thread_id().to_string(),
        });
    }
    if host_ctx.session_uuid() != &loaded.intent.origin_session_uuid {
        return Err(HandoffError::WrongOriginSessionUuid {
            expected: loaded.intent.origin_session_uuid.to_string(),
            actual: host_ctx.session_uuid().to_string(),
        });
    }
    if let Some(record) = loaded.receipt.as_ref() {
        record.validate_against(&loaded.intent)?;
    }
    if let Some(conflict) = loaded.receipt_conflict.as_ref() {
        let Some(actual_digest) = loaded.receipt_digest.as_ref() else {
            return Err(HandoffError::Notification(
                NotificationError::CorruptRecord {
                    file: RECEIPT_CONFLICT_FILE.to_string(),
                    reason: format!("{RECEIPT_CONFLICT_FILE} exists without {RECEIPT_FILE}"),
                },
            ));
        };
        conflict.validate_against(&loaded.intent, actual_digest)?;
    }
    Ok(())
}

fn verify_claim_receipt(
    expected: &ClaimReceipt,
    actual: &ClaimReceipt,
) -> Result<(), HandoffError> {
    if expected.version != actual.version {
        return Err(HandoffError::ClaimReceiptMismatch {
            field: "version",
            expected: expected.version.to_string(),
            actual: actual.version.to_string(),
        });
    }
    check_receipt_field("run_id", expected.run_id.as_str(), actual.run_id.as_str())?;
    check_receipt_field(
        "task_id",
        expected.task_id.as_str(),
        actual.task_id.as_str(),
    )?;
    check_receipt_field(
        "origin_thread_id",
        expected.origin_thread_id.as_str(),
        actual.origin_thread_id.as_str(),
    )?;
    check_receipt_field(
        "origin_session_uuid",
        expected.origin_session_uuid.as_str(),
        actual.origin_session_uuid.as_str(),
    )?;
    check_receipt_field(
        "message_id",
        expected.message_id.as_str(),
        actual.message_id.as_str(),
    )?;
    check_receipt_field(
        "event_id",
        expected.event_id.as_str(),
        actual.event_id.as_str(),
    )?;
    if expected.delivery_outcome != actual.delivery_outcome {
        return Err(HandoffError::ClaimReceiptMismatch {
            field: "delivery_outcome",
            expected: expected.delivery_outcome.to_string(),
            actual: actual.delivery_outcome.to_string(),
        });
    }
    check_receipt_field(
        "payload_digest",
        expected.payload_digest.as_str(),
        actual.payload_digest.as_str(),
    )?;
    check_receipt_field(
        "claimed_at",
        expected.claimed_at.as_str(),
        actual.claimed_at.as_str(),
    )?;
    check_receipt_field(
        "binding_digest",
        expected.binding_digest.as_str(),
        actual.binding_digest.as_str(),
    )?;
    Ok(())
}

fn check_receipt_field(
    field: &'static str,
    expected: &str,
    actual: &str,
) -> Result<(), HandoffError> {
    if expected != actual {
        return Err(HandoffError::ClaimReceiptMismatch {
            field,
            expected: expected.to_string(),
            actual: actual.to_string(),
        });
    }
    Ok(())
}

fn verify_non_inconsistent_status<B: ProtocolBackend>(
    base_path: &Path,
    backend: &B,
    run_id: &RunId,
) -> Result<RunStatus, HandoffError> {
    let status = backend.query_status(base_path, run_id)?;
    if status.state == RunState::Inconsistent || !status.issues.is_empty() {
        return Err(HandoffError::InvalidRunState {
            run_id: run_id.to_string(),
            expected: "consistent run state".to_string(),
            actual: status.state,
            issues: status.issues,
        });
    }
    Ok(status)
}

fn find_exact_child_safe(
    parent: &Path,
    expected: &str,
) -> Result<Option<(PathBuf, fs::Metadata)>, HandoffError> {
    let read_dir = fs::read_dir(parent).map_err(|err| {
        HandoffError::Simulation(SimulationError::Io {
            operation: "read protocol directory",
            message: err.to_string(),
        })
    })?;
    let mut matched: Option<(PathBuf, fs::Metadata)> = None;
    for entry_res in read_dir {
        let entry = entry_res.map_err(|err| {
            HandoffError::Simulation(SimulationError::Io {
                operation: "read protocol directory entry",
                message: err.to_string(),
            })
        })?;
        let raw_name = entry.file_name();
        let Some(name_str) = raw_name.to_str() else {
            continue;
        };
        if name_str == expected {
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).map_err(|err| {
                HandoffError::Simulation(SimulationError::Io {
                    operation: "inspect protocol directory entry",
                    message: err.to_string(),
                })
            })?;
            if is_reparse_or_symlink(&meta) {
                return Err(HandoffError::UnsafePath {
                    path: expected.to_string(),
                    reason: "symlink, junction, or reparse point is forbidden".to_string(),
                });
            }
            matched = Some((path, meta));
        } else if name_str.eq_ignore_ascii_case(expected) {
            return Err(HandoffError::UnsafePath {
                path: name_str.to_string(),
                reason: format!("case alias conflicts with canonical '{expected}'"),
            });
        }
    }
    Ok(matched)
}

fn require_dir_child_safe(
    parent: &Path,
    child_name: &str,
    run_id: &RunId,
) -> Result<PathBuf, HandoffError> {
    let Some((path, meta)) = find_exact_child_safe(parent, child_name)? else {
        return Err(HandoffError::Protocol(ProtocolError::RunNotFound {
            run_id: run_id.to_string(),
        }));
    };
    if !meta.is_dir() {
        return Err(HandoffError::UnsafePath {
            path: child_name.to_string(),
            reason: "expected protocol directory is not a directory".to_string(),
        });
    }
    Ok(path)
}

fn resolve_existing_run_dir(base_path: &Path, run_id: &RunId) -> Result<PathBuf, HandoffError> {
    verify_base_path_safe(base_path)?;
    verify_base_dir_exists(base_path)?;
    let store_dir = require_dir_child_safe(base_path, STORE_DIR_NAME, run_id)?;
    let runs_dir = require_dir_child_safe(&store_dir, RUNS_DIR_NAME, run_id)?;
    require_dir_child_safe(&runs_dir, run_id.as_str(), run_id)
}

const RUN_TEMP_PREFIX: &str = ".pairtern-tmp-";
const CANONICAL_RUN_FILES: [&str; 5] = [
    RUN_FILE,
    DELIVERY_FILE,
    CLAIM_FILE,
    RESOLUTION_FILE,
    ACK_FILE,
];

fn is_recognized_run_temp_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(RUN_TEMP_PREFIX) else {
        return false;
    };
    let Some(suffix) = CANONICAL_RUN_FILES
        .iter()
        .find_map(|canonical| rest.strip_prefix(canonical)?.strip_prefix('.'))
    else {
        return false;
    };
    let mut parts = suffix.split('.');
    let (Some(pid_str), Some(seq_str), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    !pid_str.is_empty()
        && pid_str.bytes().all(|b| b.is_ascii_digit())
        && !seq_str.is_empty()
        && seq_str.bytes().all(|b| b.is_ascii_digit())
}

struct RunDirScan {
    run: Option<PathBuf>,
    delivery: Option<PathBuf>,
    claim: Option<PathBuf>,
    resolution: Option<PathBuf>,
    ack: Option<PathBuf>,
    issues: Vec<String>,
}

fn scan_run_dir_strict(run_dir: &Path) -> Result<RunDirScan, HandoffError> {
    let read_dir = fs::read_dir(run_dir).map_err(|err| {
        HandoffError::Simulation(SimulationError::Io {
            operation: "read protocol run directory",
            message: err.to_string(),
        })
    })?;

    let mut canonical_paths: [Option<PathBuf>; 5] = [None, None, None, None, None];
    let mut issues = Vec::new();

    for entry_res in read_dir {
        let entry = entry_res.map_err(|err| {
            HandoffError::Simulation(SimulationError::Io {
                operation: "read protocol run directory entry",
                message: err.to_string(),
            })
        })?;
        let raw_name = entry.file_name();
        let exact_utf8 = raw_name.to_str();
        let display_name = raw_name.to_string_lossy().into_owned();
        let entry_path = entry.path();

        if exact_utf8.is_some_and(is_recognized_run_temp_name) {
            match fs::symlink_metadata(&entry_path) {
                Ok(meta) => {
                    if is_reparse_or_symlink(&meta) {
                        return Err(HandoffError::UnsafePath {
                            path: display_name,
                            reason: "symlink, junction, or reparse point is forbidden".to_string(),
                        });
                    }
                    if !meta.is_file() {
                        return Err(HandoffError::UnsafePath {
                            path: display_name,
                            reason: "transient protocol publish entry is not a regular file"
                                .to_string(),
                        });
                    }
                    continue;
                }
                Err(err)
                    if err.kind() == std::io::ErrorKind::NotFound
                        || (cfg!(windows)
                            && err.kind() == std::io::ErrorKind::PermissionDenied) =>
                {
                    // Recognized transient temp file vanished or is delete-pending after hard_link.
                    match entry.file_type() {
                        Ok(ft) if ft.is_file() && !ft.is_symlink() => continue,
                        Ok(_) => {
                            return Err(HandoffError::UnsafePath {
                                path: display_name,
                                reason: "transient protocol publish entry is not a regular file"
                                    .to_string(),
                            });
                        }
                        Err(ft_err) if ft_err.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(_) => {
                            return Err(HandoffError::Simulation(SimulationError::Io {
                                operation: "inspect protocol run directory entry",
                                message: err.to_string(),
                            }));
                        }
                    }
                }
                Err(err) => {
                    return Err(HandoffError::Simulation(SimulationError::Io {
                        operation: "inspect protocol run directory entry",
                        message: err.to_string(),
                    }));
                }
            }
        }

        let Some(name_str) = exact_utf8 else {
            if fs::symlink_metadata(&entry_path).is_ok_and(|meta| is_reparse_or_symlink(&meta)) {
                return Err(HandoffError::UnsafePath {
                    path: display_name,
                    reason: "symlink, junction, or reparse point is forbidden".to_string(),
                });
            }
            issues.push(format!(
                "unexpected non-UTF-8 entry '{display_name}' in run directory"
            ));
            continue;
        };

        let meta = fs::symlink_metadata(&entry_path).map_err(|err| {
            HandoffError::Simulation(SimulationError::Io {
                operation: "inspect protocol run directory entry",
                message: err.to_string(),
            })
        })?;

        if is_reparse_or_symlink(&meta) {
            return Err(HandoffError::UnsafePath {
                path: display_name,
                reason: "symlink, junction, or reparse point is forbidden".to_string(),
            });
        }

        if let Some(idx) = CANONICAL_RUN_FILES.iter().position(|&c| c == name_str) {
            if !meta.is_file() {
                return Err(HandoffError::UnsafePath {
                    path: display_name,
                    reason: "protocol record path is not a regular file".to_string(),
                });
            }
            canonical_paths[idx] = Some(entry_path);
        } else if let Some(canonical) = CANONICAL_RUN_FILES
            .iter()
            .find(|&&c| name_str.eq_ignore_ascii_case(c))
        {
            return Err(HandoffError::UnsafePath {
                path: display_name,
                reason: format!("case alias conflicts with canonical '{canonical}'"),
            });
        } else if meta.is_dir() {
            issues.push(format!(
                "unexpected directory '{display_name}' in run directory"
            ));
        } else {
            issues.push(format!(
                "unexpected entry '{display_name}' in run directory"
            ));
        }
    }

    Ok(RunDirScan {
        run: canonical_paths[0].take(),
        delivery: canonical_paths[1].take(),
        claim: canonical_paths[2].take(),
        resolution: canonical_paths[3].take(),
        ack: canonical_paths[4].take(),
        issues,
    })
}

fn read_strict_protocol_file<T: DeserializeOwned>(
    file_path: &Path,
    file_name: &str,
) -> Result<T, HandoffError> {
    let bytes = read_bounded_regular_file(file_path, file_name)?;
    parse_strict_json_object::<T>(&bytes, file_name).map_err(|err| match err {
        NotificationError::CorruptRecord { file, reason } => {
            HandoffError::Protocol(ProtocolError::CorruptRecord { file, reason })
        }
        other => HandoffError::Notification(other),
    })
}

fn read_optional_strict_protocol_record<T: DeserializeOwned>(
    run_dir: &Path,
    file_name: &str,
) -> Result<Option<T>, HandoffError> {
    let Some((file_path, meta)) = find_exact_child_safe(run_dir, file_name)? else {
        return Ok(None);
    };
    if !meta.is_file() {
        return Err(HandoffError::UnsafePath {
            path: file_name.to_string(),
            reason: "protocol record path is not a regular file".to_string(),
        });
    }
    read_strict_protocol_file(&file_path, file_name).map(Some)
}

fn read_strict_protocol_record<T: DeserializeOwned>(
    base_path: &Path,
    run_id: &RunId,
    file_name: &str,
) -> Result<T, HandoffError> {
    let run_dir = resolve_existing_run_dir(base_path, run_id)?;
    let Some(record) = read_optional_strict_protocol_record::<T>(&run_dir, file_name)? else {
        return Err(HandoffError::Protocol(ProtocolError::CorruptRecord {
            file: file_name.to_string(),
            reason: "required protocol record file is missing".to_string(),
        }));
    };
    Ok(record)
}

fn build_claimed_run_status(
    run: &RunRecord,
    delivery: &DeliveryRecord,
    claim: &ClaimRecord,
) -> RunStatus {
    let (state, next_action) = match delivery.outcome {
        DeliveryOutcome::Success => (
            RunState::ReviewClaimed,
            "complete independent review and record resolution",
        ),
        DeliveryOutcome::Failure => (
            RunState::ExplanationClaimed,
            "explain delivery failure and record resolution",
        ),
    };
    RunStatus {
        run_key: run.run_id.to_string(),
        state,
        task_id: Some(run.task_id.clone()),
        origin_thread_id: Some(claim.origin_thread_id.clone()),
        message_id: Some(delivery.message_id.clone()),
        delivery_outcome: Some(delivery.outcome),
        resolution_decision: None,
        resolved_at: None,
        acknowledged_at: None,
        verify_ack_only: false,
        next_action: next_action.to_string(),
        issues: Vec::new(),
    }
}

pub(crate) fn load_strict_verified_artifact(
    base_path: &Path,
    run: &RunRecord,
    delivery: &DeliveryRecord,
) -> Result<(DeliveryArtifact, Digest), HandoffError> {
    verify_base_path_safe(base_path)?;
    let artifact_file_path = resolve_existing_artifact_file(base_path, &run.run_id)?;
    let raw_bytes = read_bounded_regular_file(&artifact_file_path, ARTIFACT_FILE)?;
    let text = String::from_utf8(raw_bytes).map_err(|_| {
        HandoffError::Simulation(SimulationError::ArtifactCorrupt {
            path: ARTIFACT_FILE.to_string(),
            reason: "artifact file is not valid UTF-8".to_string(),
        })
    })?;
    reject_duplicate_json_keys(&text).map_err(|reason| {
        HandoffError::Simulation(SimulationError::ArtifactCorrupt {
            path: ARTIFACT_FILE.to_string(),
            reason,
        })
    })?;
    Ok(load_verified_artifact(base_path, run, delivery)?)
}

fn expected_pre_claim_state(outcome: DeliveryOutcome) -> RunState {
    match outcome {
        DeliveryOutcome::Success => RunState::AwaitingReview,
        DeliveryOutcome::Failure => RunState::AwaitingExplanation,
    }
}

fn expected_claimed_state(outcome: DeliveryOutcome) -> RunState {
    match outcome {
        DeliveryOutcome::Success => RunState::ReviewClaimed,
        DeliveryOutcome::Failure => RunState::ExplanationClaimed,
    }
}

fn inspect_pre_claim_status(
    base_path: &Path,
    run: &RunRecord,
    delivery: &DeliveryRecord,
) -> Result<RunStatus, HandoffError> {
    let run_dir = resolve_existing_run_dir(base_path, &run.run_id)?;
    let scan = scan_run_dir_strict(&run_dir)?;
    let mut dir_issues = scan.issues;
    if scan.run.is_none() {
        dir_issues.push("missing required run.json".to_string());
    }
    if scan.delivery.is_none() {
        dir_issues.push("missing required delivery.json".to_string());
    }
    if !dir_issues.is_empty() {
        return Ok(RunStatus {
            run_key: run.run_id.to_string(),
            state: RunState::Inconsistent,
            task_id: Some(run.task_id.clone()),
            origin_thread_id: Some(run.origin_thread_id.clone()),
            message_id: Some(delivery.message_id.clone()),
            delivery_outcome: Some(delivery.outcome),
            resolution_decision: None,
            resolved_at: None,
            acknowledged_at: None,
            verify_ack_only: false,
            next_action: String::new(),
            issues: dir_issues,
        });
    }

    let existing_claim: Option<ClaimRecord> = match scan.claim {
        Some(path) => Some(read_strict_protocol_file(&path, CLAIM_FILE)?),
        None => None,
    };
    let existing_resolution: Option<ResolutionRecord> = match scan.resolution {
        Some(path) => Some(read_strict_protocol_file(&path, RESOLUTION_FILE)?),
        None => None,
    };
    let existing_ack: Option<AckRecord> = match scan.ack {
        Some(path) => Some(read_strict_protocol_file(&path, ACK_FILE)?),
        None => None,
    };

    let (state, issues) = match (existing_claim, existing_resolution, existing_ack) {
        (None, None, None) => (expected_pre_claim_state(delivery.outcome), Vec::new()),
        (Some(claim), None, None) => {
            claim.validate_against(run, delivery)?;
            (expected_claimed_state(delivery.outcome), Vec::new())
        }
        (Some(claim), Some(resolution), None) => {
            claim.validate_against(run, delivery)?;
            resolution.validate_against(run, delivery, &claim)?;
            (RunState::AckPending, Vec::new())
        }
        (Some(claim), Some(resolution), Some(ack)) => {
            claim.validate_against(run, delivery)?;
            resolution.validate_against(run, delivery, &claim)?;
            ack.validate_against(run, delivery, &claim, &resolution)?;
            (RunState::Completed, Vec::new())
        }
        (None, Some(_), _) => (
            RunState::Inconsistent,
            vec!["out-of-order record: resolution.json exists without claim.json".to_string()],
        ),
        (_, None, Some(_)) => (
            RunState::Inconsistent,
            vec!["out-of-order record: ack.json exists without resolution.json".to_string()],
        ),
    };

    Ok(RunStatus {
        run_key: run.run_id.to_string(),
        state,
        task_id: Some(run.task_id.clone()),
        origin_thread_id: Some(run.origin_thread_id.clone()),
        message_id: Some(delivery.message_id.clone()),
        delivery_outcome: Some(delivery.outcome),
        resolution_decision: None,
        resolved_at: None,
        acknowledged_at: None,
        verify_ack_only: matches!(state, RunState::AckPending),
        next_action: String::new(),
        issues,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Barrier, Mutex};
    use std::thread;
    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::host::MockHost;
    use crate::notification::{intent_path, notification_dir};
    use crate::query::query_status;
    use crate::workflow::SyntheticClock;

    static UNIT_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct ScopedTempDir(PathBuf);

    impl ScopedTempDir {
        fn new(label: &str) -> Self {
            let base = std::env::temp_dir();
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            for attempt in 0..2048u64 {
                let seq = UNIT_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
                let dir = base.join(format!(
                    "pairtern-handoff-unit-{label}-{nanos:x}-{seq}-{attempt}"
                ));
                match fs::create_dir(&dir) {
                    Ok(()) => return Self(dir),
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(err) => panic!("failed to create unit temp dir: {err}"),
                }
            }
            panic!("failed to allocate unique unit temp dir for '{label}'");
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

    struct FailOnTickClock {
        inner: SyntheticClock,
        fail_at_tick: usize,
        ticks: usize,
    }

    impl FailOnTickClock {
        fn new(fail_at_tick: usize) -> Self {
            Self {
                inner: SyntheticClock::default(),
                fail_at_tick,
                ticks: 0,
            }
        }
    }

    impl SimulationClock for FailOnTickClock {
        fn next_timestamp(&mut self) -> Result<Timestamp, SimulationError> {
            self.ticks += 1;
            if self.ticks == self.fail_at_tick {
                return Err(SimulationError::Io {
                    operation: "simulated interruption before intent",
                    message: "interrupted at tick 4".to_string(),
                });
            }
            self.inner.next_timestamp()
        }
    }

    #[test]
    fn concurrent_first_dispatch_stress_80_rounds_single_winner_and_host_call() {
        let ctx = HostContext::new(
            "11111111-2222-4333-8444-555555555555",
            "origin-thread-alpha",
        )
        .expect("valid context");
        let rounds = 80usize;
        let workers = 6usize;

        for round in 0..rounds {
            let tmp = ScopedTempDir::new("first-dispatch-stress");
            let run_id =
                RunId::new(format!("handoff-notify-race-{round:03}")).expect("valid run_id");
            let setup_host = MockHost::accepting();
            let mut interrupt_clock = FailOnTickClock::new(4);
            let interrupted = start_handoff_with_deps(
                tmp.path(),
                &ctx,
                HandoffStartOptions::with_run_id(SimulationScenario::Correct, run_id.clone()),
                &W02ProtocolBackend,
                &mut interrupt_clock,
                &setup_host,
            );
            assert!(matches!(
                interrupted,
                Err(HandoffError::Simulation(SimulationError::Io { .. }))
            ));
            assert_eq!(setup_host.invocation_count(), 0);
            assert!(!intent_path(tmp.path(), &run_id).exists());

            let race_host = Arc::new(MockHost::accepting());
            let barrier = Arc::new(Barrier::new(workers));
            let results: Mutex<Vec<Result<NotificationDispatchReport, HandoffError>>> =
                Mutex::new(Vec::with_capacity(workers));

            thread::scope(|s| {
                for _ in 0..workers {
                    let b = Arc::clone(&barrier);
                    let h = Arc::clone(&race_host);
                    let base = tmp.path();
                    let ctx_ref = &ctx;
                    let run_ref = &run_id;
                    let res_ref = &results;
                    s.spawn(move || {
                        let mut clock = UtcClock::new();
                        b.wait();
                        let out = dispatch_initial_handoff_notification_with_deps(
                            base,
                            ctx_ref,
                            run_ref,
                            &W02ProtocolBackend,
                            &mut clock,
                            h.as_ref(),
                        );
                        res_ref.lock().unwrap_or_else(|p| p.into_inner()).push(out);
                    });
                }
            });

            let outcomes = results.into_inner().expect("results lock");
            assert_eq!(outcomes.len(), workers);
            let mut winners = Vec::new();
            let mut observers = Vec::new();
            for outcome in outcomes {
                let report = outcome.unwrap_or_else(|err| {
                    panic!("round {round}: unexpected concurrent first-dispatch error: {err}")
                });
                if report.dispatched_now {
                    winners.push(report);
                } else {
                    observers.push(report);
                }
            }

            assert_eq!(
                winners.len(),
                1,
                "round {round}: exactly one worker must win initial dispatch"
            );
            assert_eq!(observers.len(), workers - 1);
            assert_eq!(
                race_host.invocation_count(),
                1,
                "round {round}: host must be invoked exactly once"
            );
            assert!(winners[0].receipt.is_accepted());
            for obs in &observers {
                assert_eq!(obs.intent, winners[0].intent);
            }

            // Strict durable state verification.
            let inspected = inspect_handoff_notification(tmp.path(), &ctx, &run_id)
                .expect("durable inspection succeeds");
            assert_eq!(inspected.intent, winners[0].intent);
            assert!(inspected.receipt.is_accepted());
            assert_eq!(inspected.status.state, RunState::AwaitingReview);
            assert!(inspected.status.issues.is_empty());

            let mut notify_entries: Vec<String> =
                fs::read_dir(notification_dir(tmp.path(), &run_id))
                    .expect("read notification dir")
                    .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
                    .collect();
            notify_entries.sort();
            assert_eq!(notify_entries, vec![INTENT_FILE, RECEIPT_FILE]);

            let status = query_status(tmp.path(), &run_id).expect("query_status");
            assert_eq!(status.state, RunState::AwaitingReview);
            assert!(status.issues.is_empty());
        }
    }
}
