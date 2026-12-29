use std::ffi::OsStr;
use std::fmt::{self, Write as _};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use sha2::{Digest as _, Sha256};

use crate::protocol::{
    AckRecord, ClaimDeliveryInput, ClaimRecord, CreateRunInput, DeliveryOutcome, DeliveryReceipt,
    DeliveryRecord, DeliveryStatus, Digest, MessageId, NonEmptyText, PROTOCOL_VERSION,
    ProtocolError, RecordAckInput, RecordDeliveryInput, RecordResolutionInput, ResolutionDecision,
    ResolutionRecord, RunId, RunRecord, RunState, TaskId, ThreadId, Timestamp,
};
use crate::query::{RunStatus, query_status};
use crate::simulation::{
    ARTIFACT_FILE, ARTIFACTS_DIR_NAME, DeliveryArtifact, SIMULATED_MESSAGE_ID,
    SIMULATED_ORIGIN_THREAD_ID, SIMULATED_TASK_ID, SimulationScenario, StopAfter,
    compute_sha256_digest, evaluate_persisted_artifact, execute_simulated_task,
    fixed_task_input_digest, is_valid_sha256_digest,
};
use crate::storage::{
    CLAIM_FILE, DELIVERY_FILE, RESOLUTION_FILE, RUN_FILE, RUNS_DIR_NAME, STORE_DIR_NAME,
    claim_delivery, create_run, record_ack, record_delivery, record_resolution,
};

pub const MAX_ARTIFACT_BYTES: u64 = 1024 * 1024;

const ARTIFACT_TEMP_PREFIX: &str = ".pairtern-artifact-tmp-";
const SYNTHETIC_DEFAULT_UNIX_SECS: u64 = 1_775_001_600; // 2026-04-01T00:00:00Z

static RUN_ID_COUNTER: AtomicU64 = AtomicU64::new(0);
static ARTIFACT_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimulationError {
    Protocol(ProtocolError),
    ArtifactAlreadyExists {
        run_id: String,
    },
    ArtifactMissing {
        path: String,
    },
    ArtifactCorrupt {
        path: String,
        reason: String,
    },
    ArtifactTampered {
        expected_digest: String,
        actual_digest: String,
    },
    ArtifactBindingMismatch {
        field: &'static str,
        expected: String,
        actual: String,
    },
    UnsafeArtifactPath {
        path: String,
        reason: String,
    },
    InconsistentState {
        run_id: String,
        expected: String,
        actual: RunState,
        issues: Vec<String>,
    },
    StageFailure {
        stage: &'static str,
        message: String,
    },
    Io {
        operation: &'static str,
        message: String,
    },
}

impl fmt::Display for SimulationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Protocol(err) => write!(f, "{err}"),
            Self::ArtifactAlreadyExists { run_id } => {
                write!(f, "artifact for run '{run_id}' already exists")
            }
            Self::ArtifactMissing { path } => {
                write!(f, "required artifact '{path}' is missing")
            }
            Self::ArtifactCorrupt { path, reason } => {
                write!(f, "corrupt artifact '{path}': {reason}")
            }
            Self::ArtifactTampered {
                expected_digest,
                actual_digest,
            } => {
                write!(
                    f,
                    "artifact integrity check failed: expected digest '{expected_digest}', got '{actual_digest}'"
                )
            }
            Self::ArtifactBindingMismatch {
                field,
                expected,
                actual,
            } => {
                write!(
                    f,
                    "artifact binding mismatch for '{field}': expected '{expected}', got '{actual}'"
                )
            }
            Self::UnsafeArtifactPath { path, reason } => {
                write!(f, "unsafe artifact path '{path}': {reason}")
            }
            Self::InconsistentState {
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
            Self::StageFailure { stage, message } => {
                write!(f, "simulation stage '{stage}' failed: {message}")
            }
            Self::Io { operation, message } => {
                write!(f, "I/O error during {operation}: {message}")
            }
        }
    }
}

impl std::error::Error for SimulationError {}

impl From<ProtocolError> for SimulationError {
    fn from(value: ProtocolError) -> Self {
        Self::Protocol(value)
    }
}

pub trait SimulationClock {
    fn next_timestamp(&mut self) -> Result<Timestamp, SimulationError>;
}

#[derive(Debug, Default)]
pub struct UtcClock {
    last_unix_secs: Option<u64>,
}

impl UtcClock {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SimulationClock for UtcClock {
    fn next_timestamp(&mut self) -> Result<Timestamp, SimulationError> {
        let current = current_utc_unix_secs().unwrap_or(SYNTHETIC_DEFAULT_UNIX_SECS);
        let next = match self.last_unix_secs {
            Some(prev) if current <= prev => prev.saturating_add(1),
            _ => current,
        };
        self.last_unix_secs = Some(next);
        format_utc_rfc3339(next)
    }
}

#[derive(Debug, Clone)]
pub struct SyntheticClock {
    next_unix_secs: u64,
}

impl SyntheticClock {
    pub fn new(start_unix_secs: u64) -> Self {
        Self {
            next_unix_secs: start_unix_secs,
        }
    }
}

impl Default for SyntheticClock {
    fn default() -> Self {
        Self::new(SYNTHETIC_DEFAULT_UNIX_SECS)
    }
}

impl SimulationClock for SyntheticClock {
    fn next_timestamp(&mut self) -> Result<Timestamp, SimulationError> {
        let ts = format_utc_rfc3339(self.next_unix_secs)?;
        self.next_unix_secs = self.next_unix_secs.saturating_add(1);
        Ok(ts)
    }
}

pub trait ProtocolBackend {
    fn create_run(
        &self,
        base_path: &Path,
        input: CreateRunInput,
    ) -> Result<RunRecord, ProtocolError>;
    fn record_delivery(
        &self,
        base_path: &Path,
        input: RecordDeliveryInput,
    ) -> Result<DeliveryReceipt, ProtocolError>;
    fn claim_delivery(
        &self,
        base_path: &Path,
        input: ClaimDeliveryInput,
    ) -> Result<ClaimRecord, ProtocolError>;
    fn record_resolution(
        &self,
        base_path: &Path,
        input: RecordResolutionInput,
    ) -> Result<ResolutionRecord, ProtocolError>;
    fn record_ack(
        &self,
        base_path: &Path,
        input: RecordAckInput,
    ) -> Result<AckRecord, ProtocolError>;
    fn query_status(&self, base_path: &Path, run_id: &RunId) -> Result<RunStatus, ProtocolError>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct W02ProtocolBackend;

impl ProtocolBackend for W02ProtocolBackend {
    fn create_run(
        &self,
        base_path: &Path,
        input: CreateRunInput,
    ) -> Result<RunRecord, ProtocolError> {
        create_run(base_path, input)
    }

    fn record_delivery(
        &self,
        base_path: &Path,
        input: RecordDeliveryInput,
    ) -> Result<DeliveryReceipt, ProtocolError> {
        record_delivery(base_path, input)
    }

    fn claim_delivery(
        &self,
        base_path: &Path,
        input: ClaimDeliveryInput,
    ) -> Result<ClaimRecord, ProtocolError> {
        claim_delivery(base_path, input)
    }

    fn record_resolution(
        &self,
        base_path: &Path,
        input: RecordResolutionInput,
    ) -> Result<ResolutionRecord, ProtocolError> {
        record_resolution(base_path, input)
    }

    fn record_ack(
        &self,
        base_path: &Path,
        input: RecordAckInput,
    ) -> Result<AckRecord, ProtocolError> {
        record_ack(base_path, input)
    }

    fn query_status(&self, base_path: &Path, run_id: &RunId) -> Result<RunStatus, ProtocolError> {
        query_status(base_path, run_id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkflowStage {
    AfterCreateRun,
    AfterArtifactWritten,
    AfterDeliveryRecorded,
    AfterClaimRecorded,
    AfterResolutionRecorded,
}

pub trait StageHook {
    fn on_stage(&mut self, stage: WorkflowStage, run_id: &RunId) -> Result<(), SimulationError>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct NoopStageHook;

impl StageHook for NoopStageHook {
    fn on_stage(&mut self, _stage: WorkflowStage, _run_id: &RunId) -> Result<(), SimulationError> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimulationOptions {
    pub scenario: SimulationScenario,
    pub stop_after: Option<StopAfter>,
    pub run_id: Option<RunId>,
}

impl SimulationOptions {
    pub fn new(scenario: SimulationScenario, stop_after: Option<StopAfter>) -> Self {
        Self {
            scenario,
            stop_after,
            run_id: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimulationReport {
    pub run_id: RunId,
    pub scenario: SimulationScenario,
    pub task_id: TaskId,
    pub origin_thread_id: ThreadId,
    pub message_id: MessageId,
    pub input_digest: Digest,
    pub payload_digest: Digest,
    pub delivery_outcome: DeliveryOutcome,
    pub stopped_after: Option<StopAfter>,
    pub resolution_decision: Option<ResolutionDecision>,
    pub resolution_reason: Option<NonEmptyText>,
    pub resolution_evidence: Option<NonEmptyText>,
    pub acknowledged_at: Option<Timestamp>,
    pub status: RunStatus,
}

struct VerifiedDeliveredRun {
    run: RunRecord,
    delivery: DeliveryRecord,
}

struct VerifiedClaimedRun {
    run: RunRecord,
    delivery: DeliveryRecord,
    artifact: DeliveryArtifact,
    digest: Digest,
}

struct VerifiedResolvedRun {
    run: RunRecord,
    delivery: DeliveryRecord,
    resolution: ResolutionRecord,
}

pub fn artifact_path(base_path: &Path, run_id: &RunId) -> PathBuf {
    base_path
        .join(STORE_DIR_NAME)
        .join(ARTIFACTS_DIR_NAME)
        .join(run_id.as_str())
        .join(ARTIFACT_FILE)
}

pub fn generate_unique_run_id() -> Result<RunId, SimulationError> {
    generate_run_id("sim")
}

pub(crate) fn generate_run_id(prefix: &str) -> Result<RunId, SimulationError> {
    let seq = RUN_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let (unix_secs, nanos) = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => (duration.as_secs(), duration.subsec_nanos()),
        Err(_) => (SYNTHETIC_DEFAULT_UNIX_SECS, 0),
    };
    let compact_utc = format_compact_utc(unix_secs);
    let local_marker: usize = &seq as *const u64 as usize;

    let mut hasher = Sha256::new();
    hasher.update(unix_secs.to_le_bytes());
    hasher.update(nanos.to_le_bytes());
    hasher.update(pid.to_le_bytes());
    hasher.update(seq.to_le_bytes());
    hasher.update(local_marker.to_le_bytes());
    let hash = hasher.finalize();

    let mut suffix = String::with_capacity(8);
    for &byte in &hash[..4] {
        let _ = write!(suffix, "{byte:02x}");
    }
    let candidate = format!("{prefix}-{compact_utc}-p{pid}-{seq:04}-{suffix}");
    Ok(RunId::new(candidate)?)
}

pub fn run_simulation(
    base_path: &Path,
    scenario: SimulationScenario,
    stop_after: Option<StopAfter>,
) -> Result<SimulationReport, SimulationError> {
    let options = SimulationOptions::new(scenario, stop_after);
    let backend = W02ProtocolBackend;
    let mut clock = UtcClock::new();
    let mut hook = NoopStageHook;
    run_simulation_with_deps(base_path, options, &backend, &mut clock, &mut hook)
}

pub fn run_simulation_with_deps<B, C, H>(
    base_path: &Path,
    options: SimulationOptions,
    backend: &B,
    clock: &mut C,
    hook: &mut H,
) -> Result<SimulationReport, SimulationError>
where
    B: ProtocolBackend,
    C: SimulationClock,
    H: StageHook,
{
    let run_id = match options.run_id {
        Some(id) => id,
        None => generate_unique_run_id()?,
    };
    let task_id = TaskId::new(SIMULATED_TASK_ID)?;
    let origin_thread_id = ThreadId::new(SIMULATED_ORIGIN_THREAD_ID)?;
    let message_id = MessageId::new(SIMULATED_MESSAGE_ID)?;
    let input_digest = fixed_task_input_digest();

    // Stage 1: Exclusive reservation via W02 create_run before executing simulated work.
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
    hook.on_stage(WorkflowStage::AfterCreateRun, &run_id)?;

    // Stage 2: Execute simulated worker exactly once and persist artifact exclusively.
    let produced_at = clock.next_timestamp()?;
    let artifact = execute_simulated_task(
        options.scenario,
        &run.run_id,
        &run.task_id,
        &run.origin_thread_id,
        &message_id,
        &run.input_digest,
        produced_at,
    );
    let delivery_outcome = artifact.outcome;
    let payload_digest = write_artifact_exclusive(base_path, &artifact)?;
    hook.on_stage(WorkflowStage::AfterArtifactWritten, &run_id)?;

    // Stage 3: Record final delivery via W02 record_delivery.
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
        return Err(SimulationError::StageFailure {
            stage: "delivery",
            message: "expected fresh delivery record for newly created run".to_string(),
        });
    }
    hook.on_stage(WorkflowStage::AfterDeliveryRecorded, &run_id)?;

    let expected_pre_claim_state = match delivery_outcome {
        DeliveryOutcome::Success => RunState::AwaitingReview,
        DeliveryOutcome::Failure => RunState::AwaitingExplanation,
    };
    if options.stop_after == Some(StopAfter::Delivery) {
        let status = verify_expected_state(base_path, backend, &run_id, expected_pre_claim_state)?;
        return Ok(SimulationReport {
            run_id,
            scenario: options.scenario,
            task_id,
            origin_thread_id,
            message_id,
            input_digest,
            payload_digest,
            delivery_outcome,
            stopped_after: Some(StopAfter::Delivery),
            resolution_decision: None,
            resolution_reason: None,
            resolution_evidence: None,
            acknowledged_at: None,
            status,
        });
    }

    // Stage 4: Re-verify persisted delivery and artifact from disk before origin-thread claim.
    let verified_delivery = verify_before_claim(base_path, backend, &run_id, delivery_outcome)?;
    let claimed_at = clock.next_timestamp()?;
    let _claim = backend.claim_delivery(
        base_path,
        ClaimDeliveryInput {
            run_id: verified_delivery.run.run_id.clone(),
            task_id: verified_delivery.run.task_id.clone(),
            origin_thread_id: verified_delivery.run.origin_thread_id.clone(),
            message_id: verified_delivery.delivery.message_id.clone(),
            delivery_outcome: verified_delivery.delivery.outcome,
            payload_digest: verified_delivery.delivery.payload_digest.clone(),
            claimed_at,
        },
    )?;
    hook.on_stage(WorkflowStage::AfterClaimRecorded, &run_id)?;

    let expected_claimed_state = match delivery_outcome {
        DeliveryOutcome::Success => RunState::ReviewClaimed,
        DeliveryOutcome::Failure => RunState::ExplanationClaimed,
    };
    if options.stop_after == Some(StopAfter::Claim) {
        let status = verify_expected_state(base_path, backend, &run_id, expected_claimed_state)?;
        return Ok(SimulationReport {
            run_id,
            scenario: options.scenario,
            task_id,
            origin_thread_id,
            message_id,
            input_digest,
            payload_digest,
            delivery_outcome,
            stopped_after: Some(StopAfter::Claim),
            resolution_decision: None,
            resolution_reason: None,
            resolution_evidence: None,
            acknowledged_at: None,
            status,
        });
    }

    // Stage 5: Re-verify persisted artifact from disk, evaluate, and persist resolution.
    let verified_claimed = verify_before_review(base_path, backend, &run_id, delivery_outcome)?;
    let verdict =
        evaluate_persisted_artifact(&verified_claimed.artifact, &verified_claimed.digest)?;
    let resolved_at = clock.next_timestamp()?;
    let expected_resolution = ResolutionRecord {
        version: PROTOCOL_VERSION,
        run_id: verified_claimed.run.run_id.clone(),
        task_id: verified_claimed.run.task_id.clone(),
        origin_thread_id: verified_claimed.run.origin_thread_id.clone(),
        message_id: verified_claimed.delivery.message_id.clone(),
        delivery_outcome: verified_claimed.delivery.outcome,
        payload_digest: verified_claimed.delivery.payload_digest.clone(),
        decision: verdict.decision,
        reason: verdict.reason.clone(),
        evidence: verdict.evidence.clone(),
        resolved_at,
    };
    let resolution = backend.record_resolution(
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
        &resolution,
    )?;
    // Confirm persisted resolution is durably readable and matches expected verdict.
    let _confirmed_resolution =
        verify_before_ack(base_path, backend, &run_id, &expected_resolution)?;
    hook.on_stage(WorkflowStage::AfterResolutionRecorded, &run_id)?;

    if options.stop_after == Some(StopAfter::Resolution) {
        let verified_stopped =
            verify_before_ack(base_path, backend, &run_id, &expected_resolution)?;
        let status = verify_expected_state(base_path, backend, &run_id, RunState::AckPending)?;
        return Ok(SimulationReport {
            run_id,
            scenario: options.scenario,
            task_id,
            origin_thread_id,
            message_id,
            input_digest,
            payload_digest,
            delivery_outcome,
            stopped_after: Some(StopAfter::Resolution),
            resolution_decision: Some(verified_stopped.resolution.decision),
            resolution_reason: Some(verified_stopped.resolution.reason),
            resolution_evidence: Some(verified_stopped.resolution.evidence),
            acknowledged_at: None,
            status,
        });
    }

    // Stage 6: Obtain ACK timestamp before final verification so no injectable callback runs
    // between verifying the persisted resolution and committing ACK.
    let acknowledged_at = clock.next_timestamp()?;
    let verified_resolved = verify_before_ack(base_path, backend, &run_id, &expected_resolution)?;
    let ack = backend.record_ack(
        base_path,
        RecordAckInput {
            run_id: verified_resolved.run.run_id.clone(),
            task_id: verified_resolved.run.task_id.clone(),
            origin_thread_id: verified_resolved.run.origin_thread_id.clone(),
            message_id: verified_resolved.delivery.message_id.clone(),
            payload_digest: verified_resolved.delivery.payload_digest.clone(),
            resolution_decision: verified_resolved.resolution.decision,
            resolved_at: verified_resolved.resolution.resolved_at.clone(),
            acknowledged_at,
        },
    )?;

    let status = verify_expected_state(base_path, backend, &run_id, RunState::Completed)?;
    Ok(SimulationReport {
        run_id,
        scenario: options.scenario,
        task_id,
        origin_thread_id,
        message_id,
        input_digest,
        payload_digest,
        delivery_outcome,
        stopped_after: None,
        resolution_decision: Some(verified_resolved.resolution.decision),
        resolution_reason: Some(verified_resolved.resolution.reason),
        resolution_evidence: Some(verified_resolved.resolution.evidence),
        acknowledged_at: Some(ack.acknowledged_at),
        status,
    })
}

pub fn format_simulation_report(report: &SimulationReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "run_id: {}", report.run_id);
    let _ = writeln!(out, "scenario: {}", report.scenario);
    let _ = writeln!(out, "task_id: {}", report.task_id);
    let _ = writeln!(out, "origin_thread_id: {}", report.origin_thread_id);
    let _ = writeln!(out, "message_id: {}", report.message_id);
    let _ = writeln!(out, "delivery_outcome: {}", report.delivery_outcome);
    let _ = writeln!(out, "payload_digest: {}", report.payload_digest);
    if let Some(stop_after) = report.stopped_after {
        let _ = writeln!(out, "stopped_after: {stop_after}");
    }
    if let Some(decision) = report.resolution_decision {
        let _ = writeln!(out, "resolution: {decision}");
    }
    if let Some(reason) = &report.resolution_reason {
        let _ = writeln!(out, "resolution_reason: {reason}");
    }
    if let Some(evidence) = &report.resolution_evidence {
        let _ = writeln!(out, "resolution_evidence: {evidence}");
    }
    if let Some(ack_at) = &report.acknowledged_at {
        let _ = writeln!(
            out,
            "ack: recorded ({ack_at}; handled, does not imply accepted)"
        );
    } else if report.status.verify_ack_only {
        let _ = writeln!(out, "ack: pending (verify ACK only; do not re-review)");
    } else {
        let _ = writeln!(out, "ack: not_recorded");
    }
    let _ = writeln!(out, "state: {}", report.status.state);
    let _ = writeln!(out, "next_action: {}", report.status.next_action);
    out
}

pub fn load_verified_artifact(
    base_path: &Path,
    run: &RunRecord,
    delivery: &DeliveryRecord,
) -> Result<(DeliveryArtifact, Digest), SimulationError> {
    delivery.validate_against(run)?;
    if !is_valid_sha256_digest(&delivery.payload_digest) {
        return Err(SimulationError::ArtifactCorrupt {
            path: ARTIFACT_FILE.to_string(),
            reason: "delivery payload_digest is not a valid lowercase sha256 digest".to_string(),
        });
    }

    let artifact_file_path = resolve_existing_artifact_file(base_path, &run.run_id)?;
    let raw_bytes = read_bounded_regular_file(&artifact_file_path, ARTIFACT_FILE)?;
    let actual_digest = compute_sha256_digest(&raw_bytes);
    if actual_digest != delivery.payload_digest {
        return Err(SimulationError::ArtifactTampered {
            expected_digest: delivery.payload_digest.to_string(),
            actual_digest: actual_digest.to_string(),
        });
    }

    let text = String::from_utf8(raw_bytes).map_err(|_| SimulationError::ArtifactCorrupt {
        path: ARTIFACT_FILE.to_string(),
        reason: "artifact file is not valid UTF-8".to_string(),
    })?;
    let trimmed = text.trim_start_matches([' ', '\t', '\r', '\n']);
    if !trimmed.starts_with('{') {
        return Err(SimulationError::ArtifactCorrupt {
            path: ARTIFACT_FILE.to_string(),
            reason: "expected top-level JSON object".to_string(),
        });
    }
    let artifact: DeliveryArtifact =
        serde_json::from_str(&text).map_err(|err| SimulationError::ArtifactCorrupt {
            path: ARTIFACT_FILE.to_string(),
            reason: format!("failed to parse artifact JSON: {err}"),
        })?;

    if let Err(reason) = artifact.validate_structure() {
        return Err(SimulationError::ArtifactCorrupt {
            path: ARTIFACT_FILE.to_string(),
            reason,
        });
    }

    verify_artifact_bindings(&artifact, run, delivery)?;
    Ok((artifact, actual_digest))
}

fn verify_artifact_bindings(
    artifact: &DeliveryArtifact,
    run: &RunRecord,
    delivery: &DeliveryRecord,
) -> Result<(), SimulationError> {
    check_binding("run_id", run.run_id.as_str(), artifact.run_id.as_str())?;
    check_binding("task_id", run.task_id.as_str(), artifact.task_id.as_str())?;
    check_binding(
        "origin_thread_id",
        run.origin_thread_id.as_str(),
        artifact.origin_thread_id.as_str(),
    )?;
    check_binding(
        "message_id",
        delivery.message_id.as_str(),
        artifact.message_id.as_str(),
    )?;
    check_binding(
        "input_digest",
        run.input_digest.as_str(),
        artifact.input_digest.as_str(),
    )?;
    if artifact.outcome != delivery.outcome {
        return Err(SimulationError::ArtifactBindingMismatch {
            field: "outcome",
            expected: delivery.outcome.to_string(),
            actual: artifact.outcome.to_string(),
        });
    }
    Ok(())
}

fn check_binding(field: &'static str, expected: &str, actual: &str) -> Result<(), SimulationError> {
    if expected != actual {
        return Err(SimulationError::ArtifactBindingMismatch {
            field,
            expected: expected.to_string(),
            actual: actual.to_string(),
        });
    }
    Ok(())
}

pub(crate) fn verify_expected_state<B: ProtocolBackend>(
    base_path: &Path,
    backend: &B,
    run_id: &RunId,
    expected: RunState,
) -> Result<RunStatus, SimulationError> {
    let status = backend.query_status(base_path, run_id)?;
    if status.state != expected || !status.issues.is_empty() {
        return Err(SimulationError::InconsistentState {
            run_id: run_id.to_string(),
            expected: expected.to_string(),
            actual: status.state,
            issues: status.issues,
        });
    }
    Ok(status)
}

fn verify_before_claim<B: ProtocolBackend>(
    base_path: &Path,
    backend: &B,
    run_id: &RunId,
    expected_outcome: DeliveryOutcome,
) -> Result<VerifiedDeliveredRun, SimulationError> {
    let expected_state = match expected_outcome {
        DeliveryOutcome::Success => RunState::AwaitingReview,
        DeliveryOutcome::Failure => RunState::AwaitingExplanation,
    };
    let _status = verify_expected_state(base_path, backend, run_id, expected_state)?;

    let run: RunRecord = read_protocol_record(base_path, run_id, RUN_FILE)?;
    run.validate(run_id)?;
    let delivery: DeliveryRecord = read_protocol_record(base_path, run_id, DELIVERY_FILE)?;
    delivery.validate_against(&run)?;
    if delivery.outcome != expected_outcome {
        return Err(SimulationError::ArtifactBindingMismatch {
            field: "delivery_outcome",
            expected: expected_outcome.to_string(),
            actual: delivery.outcome.to_string(),
        });
    }
    let _verified = load_verified_artifact(base_path, &run, &delivery)?;
    Ok(VerifiedDeliveredRun { run, delivery })
}

fn verify_before_review<B: ProtocolBackend>(
    base_path: &Path,
    backend: &B,
    run_id: &RunId,
    expected_outcome: DeliveryOutcome,
) -> Result<VerifiedClaimedRun, SimulationError> {
    let expected_state = match expected_outcome {
        DeliveryOutcome::Success => RunState::ReviewClaimed,
        DeliveryOutcome::Failure => RunState::ExplanationClaimed,
    };
    let _status = verify_expected_state(base_path, backend, run_id, expected_state)?;

    let run: RunRecord = read_protocol_record(base_path, run_id, RUN_FILE)?;
    run.validate(run_id)?;
    let delivery: DeliveryRecord = read_protocol_record(base_path, run_id, DELIVERY_FILE)?;
    delivery.validate_against(&run)?;
    let claim: ClaimRecord = read_protocol_record(base_path, run_id, CLAIM_FILE)?;
    claim.validate_against(&run, &delivery)?;

    let (artifact, digest) = load_verified_artifact(base_path, &run, &delivery)?;
    Ok(VerifiedClaimedRun {
        run,
        delivery,
        artifact,
        digest,
    })
}

fn verify_before_ack<B: ProtocolBackend>(
    base_path: &Path,
    backend: &B,
    run_id: &RunId,
    expected_resolution: &ResolutionRecord,
) -> Result<VerifiedResolvedRun, SimulationError> {
    let _status = verify_expected_state(base_path, backend, run_id, RunState::AckPending)?;

    let run: RunRecord = read_protocol_record(base_path, run_id, RUN_FILE)?;
    run.validate(run_id)?;
    let delivery: DeliveryRecord = read_protocol_record(base_path, run_id, DELIVERY_FILE)?;
    delivery.validate_against(&run)?;
    let claim: ClaimRecord = read_protocol_record(base_path, run_id, CLAIM_FILE)?;
    claim.validate_against(&run, &delivery)?;
    let resolution: ResolutionRecord = read_protocol_record(base_path, run_id, RESOLUTION_FILE)?;
    resolution.validate_against(&run, &delivery, &claim)?;

    let (_artifact, actual_digest) = load_verified_artifact(base_path, &run, &delivery)?;
    if actual_digest != resolution.payload_digest {
        return Err(SimulationError::ArtifactTampered {
            expected_digest: resolution.payload_digest.to_string(),
            actual_digest: actual_digest.to_string(),
        });
    }
    verify_resolution_matches(
        "persisted resolution.json",
        expected_resolution,
        &resolution,
    )?;
    Ok(VerifiedResolvedRun {
        run,
        delivery,
        resolution,
    })
}

pub(crate) fn verify_resolution_matches(
    source: &str,
    expected: &ResolutionRecord,
    actual: &ResolutionRecord,
) -> Result<(), SimulationError> {
    let mut mismatched_fields = Vec::new();
    if expected.version != actual.version {
        mismatched_fields.push("version");
    }
    if expected.run_id != actual.run_id {
        mismatched_fields.push("run_id");
    }
    if expected.task_id != actual.task_id {
        mismatched_fields.push("task_id");
    }
    if expected.origin_thread_id != actual.origin_thread_id {
        mismatched_fields.push("origin_thread_id");
    }
    if expected.message_id != actual.message_id {
        mismatched_fields.push("message_id");
    }
    if expected.delivery_outcome != actual.delivery_outcome {
        mismatched_fields.push("delivery_outcome");
    }
    if expected.payload_digest != actual.payload_digest {
        mismatched_fields.push("payload_digest");
    }
    if expected.decision != actual.decision {
        mismatched_fields.push("decision");
    }
    if expected.reason != actual.reason {
        mismatched_fields.push("reason");
    }
    if expected.evidence != actual.evidence {
        mismatched_fields.push("evidence");
    }
    if expected.resolved_at != actual.resolved_at {
        mismatched_fields.push("resolved_at");
    }
    if !mismatched_fields.is_empty() {
        return Err(SimulationError::StageFailure {
            stage: "resolution",
            message: format!(
                "{source} does not match expected resolution record (mismatched fields: {})",
                mismatched_fields.join(", ")
            ),
        });
    }
    Ok(())
}

pub(crate) fn write_artifact_exclusive(
    base_path: &Path,
    artifact: &DeliveryArtifact,
) -> Result<Digest, SimulationError> {
    verify_base_dir_exists(base_path)?;
    let store_dir = ensure_child_dir(base_path, STORE_DIR_NAME)?;
    let artifacts_dir = ensure_child_dir(&store_dir, ARTIFACTS_DIR_NAME)?;

    if find_exact_child(&artifacts_dir, artifact.run_id.as_str())?.is_some() {
        return Err(SimulationError::ArtifactAlreadyExists {
            run_id: artifact.run_id.to_string(),
        });
    }

    let run_artifact_dir = artifacts_dir.join(artifact.run_id.as_str());
    match fs::create_dir(&run_artifact_dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            return Err(SimulationError::ArtifactAlreadyExists {
                run_id: artifact.run_id.to_string(),
            });
        }
        Err(err) => return Err(io_err("create artifact run directory", err)),
    }

    let mut bytes = serde_json::to_vec_pretty(artifact).map_err(|err| SimulationError::Io {
        operation: "serialize artifact",
        message: err.to_string(),
    })?;
    bytes.push(b'\n');
    let digest = compute_sha256_digest(&bytes);

    // Reject case aliases or unsafe reparse points before publishing result.json.
    if find_exact_child(&run_artifact_dir, ARTIFACT_FILE)?.is_some() {
        return Err(SimulationError::ArtifactAlreadyExists {
            run_id: artifact.run_id.to_string(),
        });
    }

    let seq = ARTIFACT_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_path = run_artifact_dir.join(format!("{ARTIFACT_TEMP_PREFIX}{pid}.{seq}"));

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .map_err(|err| io_err("create temporary artifact file", err))?;

    let write_res = (|| -> io::Result<()> {
        file.write_all(&bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(io_err("write temporary artifact file", err));
    }

    let target_path = run_artifact_dir.join(ARTIFACT_FILE);
    let link_res = fs::hard_link(&tmp_path, &target_path);
    let _ = fs::remove_file(&tmp_path);

    match link_res {
        Ok(()) => Ok(digest),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            Err(SimulationError::ArtifactAlreadyExists {
                run_id: artifact.run_id.to_string(),
            })
        }
        Err(err) => Err(io_err("commit artifact file", err)),
    }
}

pub(crate) fn resolve_existing_artifact_file(
    base_path: &Path,
    run_id: &RunId,
) -> Result<PathBuf, SimulationError> {
    verify_base_dir_exists(base_path)?;
    let store_dir = require_child_dir(base_path, STORE_DIR_NAME)?;
    let artifacts_dir = require_child_dir(&store_dir, ARTIFACTS_DIR_NAME)?;
    let run_artifact_dir = require_child_dir(&artifacts_dir, run_id.as_str())?;
    let Some((file_path, meta)) = find_exact_child(&run_artifact_dir, ARTIFACT_FILE)? else {
        return Err(SimulationError::ArtifactMissing {
            path: format!("{STORE_DIR_NAME}/{ARTIFACTS_DIR_NAME}/{run_id}/{ARTIFACT_FILE}"),
        });
    };
    if !meta.is_file() {
        return Err(SimulationError::UnsafeArtifactPath {
            path: ARTIFACT_FILE.to_string(),
            reason: "artifact path is not a regular file".to_string(),
        });
    }
    Ok(file_path)
}

pub(crate) fn read_protocol_record<T: DeserializeOwned>(
    base_path: &Path,
    run_id: &RunId,
    file_name: &str,
) -> Result<T, SimulationError> {
    verify_base_dir_exists(base_path)?;
    let store_dir = require_child_dir(base_path, STORE_DIR_NAME)?;
    let runs_dir = require_child_dir(&store_dir, RUNS_DIR_NAME)?;
    let run_dir = require_child_dir(&runs_dir, run_id.as_str())?;
    let Some((file_path, meta)) = find_exact_child(&run_dir, file_name)? else {
        return Err(SimulationError::Protocol(ProtocolError::CorruptRecord {
            file: file_name.to_string(),
            reason: "required protocol record file is missing".to_string(),
        }));
    };
    if !meta.is_file() {
        return Err(SimulationError::Protocol(ProtocolError::UnsafePath {
            path: file_name.to_string(),
            reason: "protocol record path is not a regular file".to_string(),
        }));
    }
    let bytes = read_bounded_regular_file(&file_path, file_name)?;
    let text = String::from_utf8(bytes).map_err(|_| {
        SimulationError::Protocol(ProtocolError::CorruptRecord {
            file: file_name.to_string(),
            reason: "protocol record file is not valid UTF-8".to_string(),
        })
    })?;
    serde_json::from_str::<T>(&text).map_err(|err| {
        SimulationError::Protocol(ProtocolError::CorruptRecord {
            file: file_name.to_string(),
            reason: format!("failed to parse protocol record JSON: {err}"),
        })
    })
}

pub(crate) fn read_bounded_regular_file(
    path: &Path,
    label: &str,
) -> Result<Vec<u8>, SimulationError> {
    let meta = fs::symlink_metadata(path).map_err(|err| io_err("inspect file", err))?;
    if is_reparse_or_symlink(&meta) {
        return Err(SimulationError::UnsafeArtifactPath {
            path: label.to_string(),
            reason: "symlink, junction, or reparse point is forbidden".to_string(),
        });
    }
    if !meta.is_file() {
        return Err(SimulationError::UnsafeArtifactPath {
            path: label.to_string(),
            reason: "path is not a regular file".to_string(),
        });
    }
    if meta.len() > MAX_ARTIFACT_BYTES {
        return Err(SimulationError::ArtifactCorrupt {
            path: label.to_string(),
            reason: format!("file exceeds maximum allowed size of {MAX_ARTIFACT_BYTES} bytes"),
        });
    }

    let file = fs::File::open(path).map_err(|err| io_err("open file", err))?;
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(MAX_ARTIFACT_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|err| io_err("read file", err))?;
    if buf.len() as u64 > MAX_ARTIFACT_BYTES {
        return Err(SimulationError::ArtifactCorrupt {
            path: label.to_string(),
            reason: format!("file exceeds maximum allowed size of {MAX_ARTIFACT_BYTES} bytes"),
        });
    }
    Ok(buf)
}

pub(crate) fn verify_base_dir_exists(base_path: &Path) -> Result<(), SimulationError> {
    let meta = fs::symlink_metadata(base_path).map_err(|err| io_err("inspect base path", err))?;
    if is_reparse_or_symlink(&meta) {
        return Err(SimulationError::UnsafeArtifactPath {
            path: base_path.display().to_string(),
            reason: "base path is a symlink, junction, or reparse point".to_string(),
        });
    }
    if !meta.is_dir() {
        return Err(SimulationError::UnsafeArtifactPath {
            path: base_path.display().to_string(),
            reason: "base path is not a directory".to_string(),
        });
    }
    Ok(())
}

pub(crate) fn ensure_child_dir(
    parent: &Path,
    child_name: &str,
) -> Result<PathBuf, SimulationError> {
    if let Some((path, meta)) = find_exact_child(parent, child_name)? {
        if !meta.is_dir() {
            return Err(SimulationError::UnsafeArtifactPath {
                path: child_name.to_string(),
                reason: "expected a directory".to_string(),
            });
        }
        return Ok(path);
    }

    let target = parent.join(child_name);
    match fs::create_dir(&target) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(io_err("create directory", err)),
    }

    match find_exact_child(parent, child_name)? {
        Some((path, meta)) if meta.is_dir() => Ok(path),
        Some(_) => Err(SimulationError::UnsafeArtifactPath {
            path: child_name.to_string(),
            reason: "expected a directory".to_string(),
        }),
        None => Err(SimulationError::Io {
            operation: "verify created directory",
            message: format!("directory '{child_name}' disappeared after creation"),
        }),
    }
}

pub(crate) fn require_child_dir(
    parent: &Path,
    child_name: &str,
) -> Result<PathBuf, SimulationError> {
    let Some((path, meta)) = find_exact_child(parent, child_name)? else {
        return Err(SimulationError::ArtifactMissing {
            path: child_name.to_string(),
        });
    };
    if !meta.is_dir() {
        return Err(SimulationError::UnsafeArtifactPath {
            path: child_name.to_string(),
            reason: "expected a directory".to_string(),
        });
    }
    Ok(path)
}

pub(crate) fn find_exact_child(
    parent: &Path,
    expected: &str,
) -> Result<Option<(PathBuf, fs::Metadata)>, SimulationError> {
    let read_dir = match fs::read_dir(parent) {
        Ok(rd) => rd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(io_err("read directory", err)),
    };

    let expected_os = OsStr::new(expected);
    let mut exact_match: Option<(PathBuf, fs::Metadata)> = None;

    for entry_res in read_dir {
        let entry = entry_res.map_err(|err| io_err("read directory entry", err))?;
        let name = entry.file_name();
        if name == expected_os {
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)
                .map_err(|err| io_err("inspect directory entry", err))?;
            if is_reparse_or_symlink(&meta) {
                return Err(SimulationError::UnsafeArtifactPath {
                    path: expected.to_string(),
                    reason: "symlink, junction, or reparse point is forbidden".to_string(),
                });
            }
            exact_match = Some((path, meta));
        } else if name.to_string_lossy().eq_ignore_ascii_case(expected) {
            return Err(SimulationError::UnsafeArtifactPath {
                path: name.to_string_lossy().into_owned(),
                reason: format!("case alias conflicts with canonical name '{expected}'"),
            });
        }
    }

    Ok(exact_match)
}

#[cfg(windows)]
pub(crate) fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

#[cfg(not(windows))]
pub(crate) fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

fn io_err(operation: &'static str, err: io::Error) -> SimulationError {
    SimulationError::Io {
        operation,
        message: err.to_string(),
    }
}

fn current_utc_unix_secs() -> Option<u64> {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    let days = i64::try_from(secs / 86_400).ok()?;
    let (year, _, _) = civil_from_days(days);
    if (1970..=9999).contains(&year) {
        Some(secs)
    } else {
        None
    }
}

fn format_utc_rfc3339(unix_secs: u64) -> Result<Timestamp, SimulationError> {
    let (year, month, day, hour, minute, second) = utc_components(unix_secs);
    let text = format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z");
    Ok(Timestamp::new(text)?)
}

fn format_compact_utc(unix_secs: u64) -> String {
    let (year, month, day, hour, minute, second) = utc_components(unix_secs);
    format!("{year:04}{month:02}{day:02}t{hour:02}{minute:02}{second:02}z")
}

fn utc_components(unix_secs: u64) -> (i64, u32, u32, u64, u64, u64) {
    let days = (unix_secs / 86_400) as i64;
    let rem = unix_secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    let (year, month, day) = civil_from_days(days);
    (year, month, day, hour, minute, second)
}

fn civil_from_days(days_since_unix_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_unix_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}
