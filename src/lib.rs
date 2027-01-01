#![forbid(unsafe_code)]

pub mod bundle;
pub mod development;
pub mod execution;
pub mod git_worktree;
pub mod handoff;
pub mod host;
pub mod monitor;
pub mod monitor_launch;
pub mod monitor_storage;
pub mod monitor_stores;
pub mod monitor_web;
#[cfg(windows)]
pub mod native;
pub mod notification;
pub mod observation;
pub mod protocol;
pub mod query;
pub mod simulation;
pub mod storage;
pub mod trusted;
pub mod workflow;

pub use handoff::{
    CLAIM_RECEIPT_VERSION, ClaimReceipt, ExternalReviewSubmission, HandoffClaimGrant, HandoffError,
    HandoffFinishReport, HandoffStartOptions, HandoffStartReport, NotificationDispatchReport,
    NotificationInspection, OriginalTaskCriteria, ReviewEvidenceBundle, UntrustedDeliveryEvidence,
    claim_handoff, claim_handoff_with_deps, compute_claim_receipt, dispatch_handoff_notification,
    dispatch_handoff_notification_with_deps, finish_handoff, finish_handoff_with_deps,
    inspect_handoff_notification, inspect_handoff_notification_with_deps, load_review_evidence,
    load_review_evidence_with_deps, start_handoff, start_handoff_with_deps,
};
pub use host::{
    CapturedNotification, EVENT_ID_PREFIX, EventId, HostContext, HostDispatchResult, HostError,
    MockHost, NotificationEvent, NotificationHost, SafeReasonCode, SessionUuid,
};
pub use monitor::{
    ChangeKindCounts, DEFAULT_MONITOR_SNAPSHOT_LIMIT, DeliveryDetailSummary, DetailFileEntry,
    DisplayCopyState, DisplayStatus, FilesDetailSummary, HostCheckFact, LastPreflightError,
    LivenessState, MAX_ALLOWED_PREVIEW, MAX_CHANGED_FILES_PREVIEW, MAX_DETAIL_FILES,
    MAX_DETAIL_RESPONSE_BYTES, MAX_EVENT_SUMMARY_BYTES, MAX_MONITOR_DISPLAY_BYTES,
    MAX_MONITOR_DISPLAY_LINES, MAX_MONITOR_DISPLAY_TEXT_BYTES, MAX_MONITOR_LIVE_BYTES,
    MAX_MONITOR_META_BYTES, MAX_PREFLIGHT_ERROR_BYTES, MAX_RECENT_EVENTS, MAX_STEP_ID_BYTES,
    MONITOR_DETAIL_SCHEMA, MONITOR_DISPLAY_AUTHORITY, MONITOR_DISPLAY_SCHEMA, MONITOR_LIVE_SCHEMA,
    MONITOR_META_SCHEMA, MONITOR_PREFLIGHT_ERROR_SCHEMA, MONITOR_SNAPSHOT_SCHEMA, MonitorActor,
    MonitorAggregator, MonitorDetailContentType, MonitorDetailKind, MonitorDetailSource,
    MonitorDisplayBinding, MonitorDisplayCopyStatus, MonitorDisplayKind, MonitorDisplayRecord,
    MonitorEventKind, MonitorLive, MonitorMeta, MonitorRunDetail, MonitorRunView, MonitorSnapshot,
    MonitorStage, MonitorStepLifecycle, NextActor, NormalizedMonitorEvent,
    NotificationDisplayStatus, NotificationSummary, ParsedMonitorEvent, ReviewDetailSummary,
    SILENCE_THRESHOLD_SECS, TaskDetailSummary, TrustedDeliverySummary, is_safe_display_run_id,
    is_valid_display_text, is_valid_step_id, query_monitor_run_detail, query_monitor_run_detail_at,
    query_monitor_snapshot, query_monitor_snapshot_at,
};
pub use notification::{
    INTENT_FILE, MAX_NOTIFICATION_BYTES, NOTIFICATION_SCHEMA_VERSION, NOTIFICATIONS_DIR_NAME,
    NotificationError, NotificationIntentRecord, NotificationReceiptRecord,
    NotificationReceiptState, NotificationReceiptStatus, RECEIPT_FILE, UncertainReason,
    build_safe_notification_message, compute_event_id, intent_path, notification_dir, receipt_path,
};
pub use protocol::{
    AckRecord, ClaimDeliveryInput, ClaimRecord, CreateRunInput, DeliveryOutcome, DeliveryReceipt,
    DeliveryRecord, DeliveryStatus, Digest, MessageId, NonEmptyText, PROTOCOL_VERSION,
    ProtocolError, RecordAckInput, RecordDeliveryInput, RecordResolutionInput, ResolutionDecision,
    ResolutionRecord, RunId, RunRecord, RunState, TaskId, ThreadId, Timestamp, validate_run_id,
    validate_version,
};
pub use query::{
    PendingReport, RunStatus, format_pending, format_status, query_pending, query_status,
};
pub use simulation::{
    ARTIFACT_FILE, ARTIFACTS_DIR_NAME, ArtifactPayload, CENTURY_LEAP_YEAR_CASES, DeliveryArtifact,
    FIXED_TASK_SPEC_JSON, FailureDetail, REQUIRED_LEAP_YEAR_CASES, ReviewVerdict,
    SIMULATED_MESSAGE_ID, SIMULATED_ORIGIN_THREAD_ID, SIMULATED_TASK_ID, SimulationScenario,
    StopAfter, SuccessCandidate, YearEvaluation, compute_sha256_digest,
    evaluate_persisted_artifact, execute_simulated_task, explain_execution_failure,
    fixed_task_input_digest, is_gregorian_leap_year, is_valid_sha256_digest,
    review_success_candidate,
};
pub use storage::{
    ACK_FILE, CLAIM_FILE, DELIVERY_FILE, RESOLUTION_FILE, RUN_FILE, RUNS_DIR_NAME, STORE_DIR_NAME,
    claim_delivery, create_run, record_ack, record_delivery, record_resolution,
};
pub use workflow::{
    MAX_ARTIFACT_BYTES, NoopStageHook, ProtocolBackend, SimulationClock, SimulationError,
    SimulationOptions, SimulationReport, StageHook, SyntheticClock, UtcClock, W02ProtocolBackend,
    WorkflowStage, artifact_path, format_simulation_report, generate_unique_run_id,
    load_verified_artifact, run_simulation, run_simulation_with_deps,
};
