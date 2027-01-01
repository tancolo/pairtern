//! Vendor-neutral L1 observation contracts, bounded event aggregation, and unified read-only snapshot query.
//!
//! L0 formal protocol records (`runs/<run_id>`), verified delivery artifacts, and notification
//! records always take precedence over provisional monitor sidecar files under
//! `.pairtern/monitor/<run_id>/`.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::development::Submission;
use crate::handoff::{HandoffError, load_strict_verified_artifact};
use crate::monitor_storage::{
    LoadedMonitorSidecar, probe_alive_lock, read_last_preflight_error_readonly,
    read_monitor_display_readonly, read_monitor_sidecar_readonly,
    read_verified_formal_record_digest_readonly, verify_monitor_query_base_path,
};
use crate::notification::{NotificationReceiptStatus, load_notification_records};
use crate::observation::{
    is_secret_label, is_secret_token, redact_and_normalize_text, truncate_utf8_with_ellipsis,
};
use crate::protocol::{
    AckRecord, ClaimRecord, DeliveryOutcome, DeliveryRecord, Digest, MessageId, ProtocolError,
    ResolutionDecision, ResolutionRecord, RunId, RunRecord, RunState, TaskId, Timestamp,
    validate_run_id,
};
use crate::query::derive_run_status;
use crate::simulation::{ArtifactPayload, SIMULATED_TASK_ID, is_valid_sha256_digest};
use crate::storage::{
    DELIVERY_FILE, RESOLUTION_FILE, RUN_FILE, RecordSlot, inspect_run_by_id, list_all_runs,
};
use crate::workflow::SimulationError;

pub const MONITOR_META_SCHEMA: &str = "pairtern.monitor.meta.v1";
pub const MONITOR_LIVE_SCHEMA: &str = "pairtern.monitor.live.v1";
pub const MONITOR_SNAPSHOT_SCHEMA: &str = "pairtern.monitor.snapshot.v1";
pub const MONITOR_PREFLIGHT_ERROR_SCHEMA: &str = "pairtern.monitor.preflight_error.v1";
pub const MONITOR_DETAIL_SCHEMA: &str = "pairtern.monitor.detail.v1";
pub const MONITOR_DISPLAY_SCHEMA: &str = "pairtern.monitor.display.v1";
pub const MONITOR_DISPLAY_AUTHORITY: &str = "non_authoritative_display_copy";

pub const MAX_MONITOR_META_BYTES: u64 = 4096;
pub const MAX_MONITOR_LIVE_BYTES: u64 = 16_383;
pub const MAX_PREFLIGHT_ERROR_BYTES: u64 = 2048;
pub const MAX_MONITOR_DISPLAY_BYTES: u64 = 16_384;
pub const MAX_MONITOR_DISPLAY_TEXT_BYTES: usize = 12_288;
pub const MAX_MONITOR_DISPLAY_LINES: usize = 200;
pub const MAX_DETAIL_FILES: usize = 64;
pub const MAX_DETAIL_RESPONSE_BYTES: usize = 48 * 1024;

const ALLOWED_HOST_CHECK_NAMES: &[&str] = &[
    "changed_files_utf8_nonempty_no_nul",
    "worktree_snapshot_stable",
    "git_linked_worktree_equivalent",
];

pub const MAX_ALLOWED_PREVIEW: usize = 8;
pub const MAX_CHANGED_FILES_PREVIEW: usize = 16;
pub const MAX_RECENT_EVENTS: usize = 15;
pub const MAX_EVENT_SUMMARY_BYTES: usize = 120;
pub const MAX_STEP_ID_BYTES: usize = 64;
pub const MAX_LABEL_BYTES: usize = 64;
pub const MAX_WORKSPACE_LABEL_BYTES: usize = 64;
pub const MAX_TASK_CODE_BYTES: usize = 80;
pub const MAX_TASK_TITLE_CHARS: usize = 120;
pub const MAX_TASK_TITLE_BYTES: usize = 360;
pub const MAX_MODEL_BYTES: usize = 64;
pub const MAX_REL_PATH_BYTES: usize = 260;

pub const DEFAULT_MONITOR_SNAPSHOT_LIMIT: usize = 50;
pub const MAX_MONITOR_SNAPSHOT_LIMIT: usize = 500;
pub const SILENCE_THRESHOLD_SECS: u64 = 90;
pub const PREFLIGHT_ERROR_WINDOW_SECS: i64 = 600;

const MAX_TRACKED_STEPS: usize = 256;
const SYNTHETIC_FALLBACK_UNIX_SECS: u64 = 1_775_001_600;

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "con", "prn", "aux", "nul", "clock$", "conin$", "conout$", "com0", "com1", "com2", "com3",
    "com4", "com5", "com6", "com7", "com8", "com9", "lpt0", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5",
    "lpt6", "lpt7", "lpt8", "lpt9",
];

const ALLOWED_PREFLIGHT_DIAGNOSTIC_CODES: &[&str] = &[
    "origin_missing",
    "origin_invalid",
    "environment_missing",
    "profile_missing",
    "profile_invalid",
    "profile",
    "host_pin",
    "host_changed",
    "invalid_pin",
    "provider_path",
    "provider_unavailable",
    "provider_read",
    "provider_changed",
    "provider_version",
    "provider_launch",
    "provider_timeout",
    "provider_exit",
    "provider_io",
    "provider_encoding",
    "provider_warning",
    "global_context",
    "workspace_context",
    "workspace_hooks_or_settings",
    "ancestor_context_risk",
    "settings",
    "context",
    "worker_directory",
    "worktree_invalid",
    "worktree_overlap",
    "worktree_not_linked",
    "worktree_dirty",
    "worktree_busy",
    "worktree_lock_failed",
    "worktree_symlink_rejected",
    "worktree_unsafe_path",
    "worktree_limit_exceeded",
    "worktree_snapshot_failed",
    "git_unavailable",
    "git_pin_mismatch",
    "git_invalid_path",
    "git_failed",
    "invalid_request",
    "invalid_prompt",
    "invalid_store_root",
    "snapshot_changed",
    "package_too_large",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MonitorActor {
    pub kind: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl MonitorActor {
    pub fn sanitized(kind: &str, label: &str, model: Option<&str>) -> Self {
        let safe_kind = sanitize_safe_code(kind, MAX_LABEL_BYTES, "unknown");
        let safe_label = sanitize_safe_label(label, MAX_LABEL_BYTES);
        let safe_model = model
            .map(|m| sanitize_safe_label(m, MAX_MODEL_BYTES))
            .filter(|m| m != "unknown");
        Self {
            kind: safe_kind,
            label: safe_label,
            model: safe_model,
        }
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if !is_valid_safe_code(&self.kind, MAX_LABEL_BYTES) {
            return Err("invalid_actor_kind");
        }
        if !is_valid_safe_label(&self.label, MAX_LABEL_BYTES) {
            return Err("invalid_actor_label");
        }
        if let Some(model) = &self.model
            && !is_valid_safe_label(model, MAX_MODEL_BYTES)
        {
            return Err("invalid_actor_model");
        }
        Ok(())
    }

    pub fn degraded_unknown() -> Self {
        Self {
            kind: "unknown".to_string(),
            label: "unknown".to_string(),
            model: None,
        }
    }
}

fn deserialize_opt_non_null_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    String::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MonitorMeta {
    pub schema: String,
    pub run_id: RunId,
    pub mode: String,
    pub orchestrator: MonitorActor,
    pub executor: MonitorActor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_label: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_opt_non_null_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub task_code: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_opt_non_null_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub task_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_preview: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    pub started_at: Timestamp,
}

impl MonitorMeta {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        run_id: RunId,
        mode: &str,
        orchestrator: MonitorActor,
        executor: MonitorActor,
        workspace_label: Option<String>,
        allowed: Option<&[String]>,
        timeout_secs: Option<u64>,
        started_at: Timestamp,
    ) -> Self {
        let safe_mode = sanitize_safe_code(mode, MAX_LABEL_BYTES, "unknown");
        let safe_workspace = workspace_label.and_then(|w| {
            let trimmed = w.trim();
            if is_safe_workspace_label(trimmed) {
                Some(trimmed.to_string())
            } else {
                None
            }
        });
        let (allowed_count, allowed_preview) = match allowed {
            Some(paths) => {
                let preview: Vec<String> = paths
                    .iter()
                    .filter(|p| is_safe_relative_path(p))
                    .take(MAX_ALLOWED_PREVIEW)
                    .cloned()
                    .collect();
                (Some(paths.len()), preview)
            }
            None => (None, Vec::new()),
        };

        Self {
            schema: MONITOR_META_SCHEMA.to_string(),
            run_id,
            mode: safe_mode,
            orchestrator,
            executor,
            workspace_label: safe_workspace,
            task_code: None,
            task_title: None,
            allowed_count,
            allowed_preview,
            timeout_secs,
            started_at,
        }
    }

    pub fn with_task_metadata(
        mut self,
        task_code: Option<String>,
        task_title: Option<String>,
    ) -> Self {
        self.task_code = task_code.filter(|code| is_valid_task_code(code));
        self.task_title = task_title.filter(|title| is_valid_task_title(title));
        self
    }

    pub fn validate(&self, expected_run_id: &RunId) -> Result<(), &'static str> {
        if self.schema != MONITOR_META_SCHEMA {
            return Err("unsupported_meta_schema");
        }
        if &self.run_id != expected_run_id {
            return Err("meta_run_id_mismatch");
        }
        if !is_valid_safe_code(&self.mode, MAX_LABEL_BYTES) {
            return Err("invalid_meta_mode");
        }
        self.orchestrator.validate()?;
        self.executor.validate()?;
        if let Some(ws) = &self.workspace_label
            && !is_safe_workspace_label(ws)
        {
            return Err("invalid_workspace_label");
        }
        if let Some(code) = &self.task_code
            && !is_valid_task_code(code)
        {
            return Err("invalid_task_code");
        }
        if let Some(title) = &self.task_title
            && !is_valid_task_title(title)
        {
            return Err("invalid_task_title");
        }
        if self.allowed_preview.len() > MAX_ALLOWED_PREVIEW {
            return Err("too_many_allowed_preview");
        }
        if let Some(count) = self.allowed_count
            && self.allowed_preview.len() > count
        {
            return Err("allowed_preview_exceeds_count");
        }
        for path in &self.allowed_preview {
            if !is_safe_relative_path(path) {
                return Err("unsafe_allowed_preview_path");
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorStage {
    Starting,
    Executing,
    VerifyingWorktree,
    RecordingDelivery,
    Notifying,
    FinishedSuccess,
    FinishedFailure,
}

impl MonitorStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Executing => "executing",
            Self::VerifyingWorktree => "verifying_worktree",
            Self::RecordingDelivery => "recording_delivery",
            Self::Notifying => "notifying",
            Self::FinishedSuccess => "finished_success",
            Self::FinishedFailure => "finished_failure",
        }
    }

    pub fn rank(self) -> u8 {
        match self {
            Self::Starting => 1,
            Self::Executing => 2,
            Self::VerifyingWorktree => 3,
            Self::RecordingDelivery => 4,
            Self::Notifying => 5,
            Self::FinishedSuccess | Self::FinishedFailure => 6,
        }
    }

    pub fn to_code(self) -> u8 {
        match self {
            Self::Starting => 1,
            Self::Executing => 2,
            Self::VerifyingWorktree => 3,
            Self::RecordingDelivery => 4,
            Self::Notifying => 5,
            Self::FinishedSuccess => 6,
            Self::FinishedFailure => 7,
        }
    }

    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Starting),
            2 => Some(Self::Executing),
            3 => Some(Self::VerifyingWorktree),
            4 => Some(Self::RecordingDelivery),
            5 => Some(Self::Notifying),
            6 => Some(Self::FinishedSuccess),
            7 => Some(Self::FinishedFailure),
            _ => None,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::FinishedSuccess | Self::FinishedFailure)
    }

    pub fn human_label(self) -> &'static str {
        match self {
            Self::Starting => "Starting dispatch",
            Self::Executing => "Executor running",
            Self::VerifyingWorktree => "Host verifying worktree",
            Self::RecordingDelivery => "Recording formal delivery",
            Self::Notifying => "Dispatching origin notification",
            Self::FinishedSuccess => "Dispatch finished (success)",
            Self::FinishedFailure => "Dispatch finished (failure)",
        }
    }

    pub fn zh_label(self) -> &'static str {
        match self {
            Self::Starting => "建档启动中",
            Self::Executing => "执行端运行中",
            Self::VerifyingWorktree => "本地主机校验工作树中",
            Self::RecordingDelivery => "记录正式交付中",
            Self::Notifying => "发送原会话通知中",
            Self::FinishedSuccess => "派发已完成（成功交付）",
            Self::FinishedFailure => "派发已完成（失败交付）",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorStepLifecycle {
    Active,
    Done,
}

impl MonitorStepLifecycle {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Done => "done",
        }
    }
}

/// Pure vendor-neutral event fact emitted by an L2 stream line translator.
///
/// Never reads wall-clock time; `source_at` is `Some` only when the source payload itself
/// provides a valid RFC 3339 timestamp. Missing timestamps are populated by the receive layer
/// from the ingest capture timestamp via `into_normalized`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedMonitorEvent {
    pub source_at: Option<Timestamp>,
    pub kind: MonitorEventKind,
    pub summary: String,
    pub exit_code: Option<i32>,
    pub step_id: Option<String>,
    pub step_lifecycle: Option<MonitorStepLifecycle>,
}

impl ParsedMonitorEvent {
    pub fn new(
        source_at: Option<Timestamp>,
        kind: MonitorEventKind,
        summary: &str,
        exit_code: Option<i32>,
        step_id: Option<String>,
        step_lifecycle: Option<MonitorStepLifecycle>,
    ) -> Self {
        let safe_step_id = step_id.filter(|id| is_valid_step_id(id));
        let safe_lifecycle = if safe_step_id.is_some() {
            step_lifecycle
        } else {
            None
        };
        Self {
            source_at,
            kind,
            summary: sanitize_event_summary(summary),
            exit_code,
            step_id: safe_step_id,
            step_lifecycle: safe_lifecycle,
        }
    }

    pub fn into_normalized(self, captured_at: Timestamp) -> NormalizedMonitorEvent {
        NormalizedMonitorEvent {
            at: self.source_at.unwrap_or(captured_at),
            kind: self.kind,
            summary: self.summary,
            exit_code: self.exit_code,
            step_id: self.step_id,
            step_lifecycle: self.step_lifecycle,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorEventKind {
    StageChanged,
    SessionStarted,
    FileRead,
    FileEdit,
    Command,
    Agent,
    Heartbeat,
    ErrorSignal,
}

impl MonitorEventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StageChanged => "stage_changed",
            Self::SessionStarted => "session_started",
            Self::FileRead => "file_read",
            Self::FileEdit => "file_edit",
            Self::Command => "command",
            Self::Agent => "agent",
            Self::Heartbeat => "heartbeat",
            Self::ErrorSignal => "error_signal",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NormalizedMonitorEvent {
    pub at: Timestamp,
    pub kind: MonitorEventKind,
    pub summary: String,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_lifecycle: Option<MonitorStepLifecycle>,
}

impl NormalizedMonitorEvent {
    pub fn new(
        at: Timestamp,
        kind: MonitorEventKind,
        summary: &str,
        exit_code: Option<i32>,
    ) -> Self {
        Self {
            at,
            kind,
            summary: sanitize_event_summary(summary),
            exit_code,
            step_id: None,
            step_lifecycle: None,
        }
    }

    pub fn with_step(
        at: Timestamp,
        kind: MonitorEventKind,
        summary: &str,
        exit_code: Option<i32>,
        step_id: Option<String>,
        step_lifecycle: Option<MonitorStepLifecycle>,
    ) -> Self {
        let safe_step_id = step_id.filter(|id| is_valid_step_id(id));
        let safe_lifecycle = if safe_step_id.is_some() {
            step_lifecycle
        } else {
            None
        };
        Self {
            at,
            kind,
            summary: sanitize_event_summary(summary),
            exit_code,
            step_id: safe_step_id,
            step_lifecycle: safe_lifecycle,
        }
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if !is_valid_event_summary(&self.summary) {
            return Err("invalid_event_summary");
        }
        if let Some(step_id) = &self.step_id
            && !is_valid_step_id(step_id)
        {
            return Err("invalid_step_id");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MonitorLive {
    pub schema: String,
    pub run_id: RunId,
    pub stage: MonitorStage,
    pub updated_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_event_at: Option<Timestamp>,
    pub observed_steps: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_step: Option<String>,
    #[serde(default)]
    pub recent_events: Vec<NormalizedMonitorEvent>,
    #[serde(default)]
    pub truncated_events: u64,
    #[serde(default)]
    pub dropped_events: u64,
    pub untrusted_provisional: bool,
}

impl MonitorLive {
    pub fn initial(run_id: RunId, started_at: Timestamp) -> Self {
        Self {
            schema: MONITOR_LIVE_SCHEMA.to_string(),
            run_id,
            stage: MonitorStage::Starting,
            updated_at: started_at.clone(),
            last_event_at: Some(started_at),
            observed_steps: 0,
            active_step: None,
            recent_events: Vec::new(),
            truncated_events: 0,
            dropped_events: 0,
            untrusted_provisional: true,
        }
    }

    pub fn validate(&self, expected_run_id: &RunId) -> Result<(), &'static str> {
        if self.schema != MONITOR_LIVE_SCHEMA {
            return Err("unsupported_live_schema");
        }
        if &self.run_id != expected_run_id {
            return Err("live_run_id_mismatch");
        }
        if !self.untrusted_provisional {
            return Err("live_must_be_provisional");
        }
        if let Some(active) = &self.active_step
            && !is_valid_event_summary(active)
        {
            return Err("invalid_active_step");
        }
        if self.recent_events.len() > MAX_RECENT_EVENTS {
            return Err("too_many_recent_events");
        }
        for ev in &self.recent_events {
            ev.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LastPreflightError {
    pub schema: String,
    pub at: Timestamp,
    pub diagnostic_code: String,
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl LastPreflightError {
    pub fn new(
        at: Timestamp,
        diagnostic_code: &str,
        mode: &str,
        label: Option<&str>,
    ) -> Option<Self> {
        if !ALLOWED_PREFLIGHT_DIAGNOSTIC_CODES.contains(&diagnostic_code) {
            return None;
        }
        let safe_mode = sanitize_safe_code(mode, MAX_LABEL_BYTES, "unknown");
        let safe_label = label.map(|l| sanitize_safe_label(l, MAX_LABEL_BYTES));
        Some(Self {
            schema: MONITOR_PREFLIGHT_ERROR_SCHEMA.to_string(),
            at,
            diagnostic_code: diagnostic_code.to_string(),
            mode: safe_mode,
            label: safe_label,
        })
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.schema != MONITOR_PREFLIGHT_ERROR_SCHEMA {
            return Err("unsupported_preflight_error_schema");
        }
        if !ALLOWED_PREFLIGHT_DIAGNOSTIC_CODES.contains(&self.diagnostic_code.as_str()) {
            return Err("disallowed_preflight_diagnostic_code");
        }
        if !is_valid_safe_code(&self.mode, MAX_LABEL_BYTES) {
            return Err("invalid_preflight_mode");
        }
        if let Some(label) = &self.label
            && !is_valid_safe_label(label, MAX_LABEL_BYTES)
        {
            return Err("invalid_preflight_label");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LivenessState {
    LockHeld,
    StaleLock,
    NotObserved,
    Unknown,
}

impl LivenessState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LockHeld => "lock_held",
            Self::StaleLock => "stale_lock",
            Self::NotObserved => "not_observed",
            Self::Unknown => "unknown",
        }
    }

    pub fn zh_label(self) -> &'static str {
        match self {
            Self::LockHeld => "调度端持锁中",
            Self::StaleLock => "残留解锁（疑似中断）",
            Self::NotObserved => "未观测到锁",
            Self::Unknown => "锁状态未知",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayStatus {
    Running,
    RunningSilent,
    Interrupted,
    CreatedUnknown,
    AwaitingReview,
    AwaitingExplanation,
    ReviewClaimed,
    ExplanationClaimed,
    AckPending,
    CompletedAccepted,
    CompletedRejected,
    CompletedFailureExplained,
    Inconsistent,
}

impl DisplayStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::RunningSilent => "running_silent",
            Self::Interrupted => "interrupted",
            Self::CreatedUnknown => "created_unknown",
            Self::AwaitingReview => "awaiting_review",
            Self::AwaitingExplanation => "awaiting_explanation",
            Self::ReviewClaimed => "review_claimed",
            Self::ExplanationClaimed => "explanation_claimed",
            Self::AckPending => "ack_pending",
            Self::CompletedAccepted => "completed_accepted",
            Self::CompletedRejected => "completed_rejected",
            Self::CompletedFailureExplained => "completed_failure_explained",
            Self::Inconsistent => "inconsistent",
        }
    }

    pub fn zh_label(self) -> &'static str {
        match self {
            Self::Running => "运行中",
            Self::RunningSilent => "运行中（静默≥90秒，非失败）",
            Self::Interrupted => "疑似中断（先查原会话，勿自动重派）",
            Self::CreatedUnknown => "已建档（实时状态未知）",
            Self::AwaitingReview => "待原会话认领与独立复核",
            Self::AwaitingExplanation => "待原会话认领与失败说明",
            Self::ReviewClaimed => "原会话已认领，独立复核中",
            Self::ExplanationClaimed => "原会话已认领，失败说明中",
            Self::AckPending => "待补确认 ACK（仅确认 ACK，不重审）",
            Self::CompletedAccepted => "已结束 · 已接受（未自动合并/整合）",
            Self::CompletedRejected => "已结束 · 已拒绝（未接受/未整合）",
            Self::CompletedFailureExplained => "已结束 · 失败已说明（无已接受交付）",
            Self::Inconsistent => "记录不一致（需人工核查）",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NextActor {
    Executor,
    Orchestrator,
    Host,
    Human,
    None,
    Unknown,
}

impl NextActor {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Executor => "executor",
            Self::Orchestrator => "orchestrator",
            Self::Host => "host",
            Self::Human => "human",
            Self::None => "none",
            Self::Unknown => "unknown",
        }
    }

    pub fn zh_label(self) -> &'static str {
        match self {
            Self::Executor => "执行端",
            Self::Orchestrator => "编排端（原会话）",
            Self::Host => "本地主机校验",
            Self::Human => "人工核查",
            Self::None => "无（已结束）",
            Self::Unknown => "未知",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationDisplayStatus {
    Accepted,
    Rejected,
    Uncertain,
    MissingUnknown,
    Conflict,
}

impl NotificationDisplayStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
            Self::Uncertain => "uncertain",
            Self::MissingUnknown => "missing_unknown",
            Self::Conflict => "conflict",
        }
    }

    pub fn zh_label(self) -> &'static str {
        match self {
            Self::Accepted => "通知已受理（非验收）",
            Self::Rejected => "通知被拒绝",
            Self::Uncertain => "通知结果不确定",
            Self::MissingUnknown => "通知回执缺失/未知",
            Self::Conflict => "通知回执或绑定冲突",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotificationSummary {
    pub status: NotificationDisplayStatus,
    pub binding_valid: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncertain_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustedDeliverySummary {
    pub verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_file_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_files_preview: Vec<String>,
    #[serde(default)]
    pub changed_files_truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_stage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_unknown_exit_code: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_mutation_after_last_command: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MonitorRunView {
    pub run_id: String,
    pub source: String,
    pub mode: String,
    pub formal_state: String,
    pub display_status: DisplayStatus,
    pub next_actor: NextActor,
    pub verify_ack_only: bool,
    pub status_note: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestrator: Option<MonitorActor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor: Option<MonitorActor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_preview: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<MonitorStage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_label: Option<String>,
    pub liveness: LivenessState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub silent_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acknowledged_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_event_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution_decision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notification: Option<NotificationSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_summary: Option<TrustedDeliverySummary>,
    #[serde(default)]
    pub observed_steps: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_step: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_events: Vec<NormalizedMonitorEvent>,
    #[serde(default)]
    pub truncated_events: u64,
    #[serde(default)]
    pub dropped_events: u64,
    pub sidecar_degraded: bool,
    pub issue_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MonitorSnapshot {
    pub schema: String,
    pub generated_at: Timestamp,
    pub store_exists: bool,
    pub has_inconsistent: bool,
    pub total_runs: usize,
    pub pending_runs: usize,
    pub completed_runs: usize,
    pub limit: usize,
    pub truncated: bool,
    pub omitted_runs: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_preflight_error: Option<LastPreflightError>,
    pub runs: Vec<MonitorRunView>,
}

/// Bounded L1 aggregator that correlates structured `Active`/`Done` step events by
/// vendor-neutral `step_id` and `step_lifecycle`, deduplicates noisy repeats, maintains
/// the 15-event ring buffer, and enforces monotonic stages, timestamps, and byte budgets.
#[derive(Debug, Clone)]
pub struct MonitorAggregator {
    live: MonitorLive,
    tracked_steps: BTreeMap<String, TrackedStep>,
    next_step_seq: u64,
}

#[derive(Debug, Clone)]
struct TrackedStep {
    seq: u64,
    last_updated_seq: u64,
    lifecycle: MonitorStepLifecycle,
    summary: String,
}

impl MonitorAggregator {
    pub fn new(run_id: RunId, started_at: Timestamp) -> Self {
        Self {
            live: MonitorLive::initial(run_id, started_at),
            tracked_steps: BTreeMap::new(),
            next_step_seq: 1,
        }
    }

    pub fn stage(&self) -> MonitorStage {
        self.live.stage
    }

    pub fn set_dropped_events(&mut self, dropped: u64) {
        self.live.dropped_events = dropped;
    }

    /// Monotonically advances stage. Never reverts to an earlier stage or overwrites terminal state.
    pub fn advance_stage(&mut self, next: MonitorStage, at: Timestamp) -> bool {
        if self.live.stage.is_terminal() {
            return false;
        }
        if next.rank() < self.live.stage.rank() || next == self.live.stage {
            return false;
        }
        self.live.stage = next;
        advance_monotonic_timestamp(&mut self.live.updated_at, &at);
        advance_monotonic_opt_timestamp(&mut self.live.last_event_at, &at);
        if next != MonitorStage::Executing {
            self.live.active_step = None;
        }
        self.push_ring_event(NormalizedMonitorEvent::new(
            at,
            MonitorEventKind::StageChanged,
            next.human_label(),
            None,
        ));
        true
    }

    /// Applies a normalized event using structured `(step_id, step_lifecycle)` correlation only.
    /// Never parses display strings, never regresses completed steps or timestamps, and never
    /// reverts stages after `Executing`.
    pub fn record_event(&mut self, mut event: NormalizedMonitorEvent) {
        if self.live.stage.is_terminal() {
            return;
        }
        event.summary = sanitize_event_summary(&event.summary);
        if event
            .step_id
            .as_deref()
            .is_some_and(|id| !is_valid_step_id(id))
        {
            event.step_id = None;
            event.step_lifecycle = None;
        } else if event.step_id.is_none() {
            event.step_lifecycle = None;
        }

        advance_monotonic_timestamp(&mut self.live.updated_at, &event.at);
        advance_monotonic_opt_timestamp(&mut self.live.last_event_at, &event.at);

        let allow_active_step = matches!(
            self.live.stage,
            MonitorStage::Starting | MonitorStage::Executing
        );

        if let (Some(step_id), Some(lifecycle)) = (event.step_id.clone(), event.step_lifecycle) {
            let seq = self.next_step_seq;
            self.next_step_seq = self.next_step_seq.saturating_add(1);

            if let Some(existing) = self.tracked_steps.get_mut(&step_id) {
                match (existing.lifecycle, lifecycle) {
                    // Completion-first: a completed step never regresses back to Active.
                    (MonitorStepLifecycle::Done, MonitorStepLifecycle::Active) => {
                        return;
                    }
                    // Duplicate Done: keep Done, deduplicate count, merge event metadata in-place.
                    (MonitorStepLifecycle::Done, MonitorStepLifecycle::Done) => {
                        existing.last_updated_seq = seq;
                        existing.summary = event.summary.clone();
                        self.merge_or_push_step_event(&step_id, event);
                        return;
                    }
                    // Duplicate Active: keep Active, deduplicate count, update active summary.
                    (MonitorStepLifecycle::Active, MonitorStepLifecycle::Active) => {
                        existing.last_updated_seq = seq;
                        existing.summary = event.summary.clone();
                        if allow_active_step {
                            self.live.active_step = Some(event.summary.clone());
                        }
                        self.merge_or_push_step_event(&step_id, event);
                        return;
                    }
                    // Active -> Done: complete step and fall back active_step to any other active step.
                    (MonitorStepLifecycle::Active, MonitorStepLifecycle::Done) => {
                        existing.lifecycle = MonitorStepLifecycle::Done;
                        existing.last_updated_seq = seq;
                        existing.summary = event.summary.clone();
                        self.recompute_active_step(allow_active_step);
                        self.merge_or_push_step_event(&step_id, event);
                        return;
                    }
                }
            }

            if self.tracked_steps.len() >= MAX_TRACKED_STEPS
                && let Some(oldest_key) = self
                    .tracked_steps
                    .iter()
                    .min_by_key(|(_, st)| st.seq)
                    .map(|(k, _)| k.clone())
            {
                self.tracked_steps.remove(&oldest_key);
            }
            self.live.observed_steps = self.live.observed_steps.saturating_add(1);
            self.tracked_steps.insert(
                step_id,
                TrackedStep {
                    seq,
                    last_updated_seq: seq,
                    lifecycle,
                    summary: event.summary.clone(),
                },
            );
            if lifecycle == MonitorStepLifecycle::Active && allow_active_step {
                self.live.active_step = Some(event.summary.clone());
            }
            self.push_ring_event(event);
            return;
        }

        // Deduplicate consecutive identical non-step heartbeats so they do not flood the ring buffer.
        if event.kind == MonitorEventKind::Heartbeat
            && let Some(last) = self.live.recent_events.last_mut()
            && last.kind == MonitorEventKind::Heartbeat
            && last.step_id.is_none()
            && last.summary == event.summary
        {
            advance_monotonic_timestamp(&mut last.at, &event.at);
            return;
        }

        self.push_ring_event(event);
    }

    pub fn snapshot_live(&self) -> MonitorLive {
        let mut live = self.live.clone();
        live.untrusted_provisional = true;
        enforce_live_byte_budget(&mut live);
        live
    }

    fn recompute_active_step(&mut self, allow_active_step: bool) {
        if !allow_active_step {
            self.live.active_step = None;
            return;
        }
        self.live.active_step = self
            .tracked_steps
            .values()
            .filter(|st| st.lifecycle == MonitorStepLifecycle::Active)
            .max_by_key(|st| st.last_updated_seq)
            .map(|st| st.summary.clone());
    }

    fn merge_or_push_step_event(&mut self, step_id: &str, event: NormalizedMonitorEvent) {
        if let Some(existing) = self
            .live
            .recent_events
            .iter_mut()
            .rev()
            .find(|ev| ev.step_id.as_deref() == Some(step_id))
        {
            advance_monotonic_timestamp(&mut existing.at, &event.at);
            existing.kind = event.kind;
            existing.summary = event.summary;
            if existing.step_lifecycle != Some(MonitorStepLifecycle::Done) {
                existing.step_lifecycle = event.step_lifecycle;
            }
            if event.exit_code.is_some() {
                existing.exit_code = event.exit_code;
            }
        } else {
            self.push_ring_event(event);
        }
    }

    fn push_ring_event(&mut self, event: NormalizedMonitorEvent) {
        if self.live.recent_events.len() >= MAX_RECENT_EVENTS {
            self.live.recent_events.remove(0);
            self.live.truncated_events = self.live.truncated_events.saturating_add(1);
        }
        self.live.recent_events.push(event);
    }
}

fn advance_monotonic_timestamp(slot: &mut Timestamp, candidate: &Timestamp) {
    let cur = parse_rfc3339_unix_secs(slot.as_str());
    let next = parse_rfc3339_unix_secs(candidate.as_str());
    let should_update = match (cur, next) {
        (Some(c), Some(n)) => n > c || (n == c && candidate.as_str() >= slot.as_str()),
        (None, Some(_)) => true,
        _ => false,
    };
    if should_update {
        *slot = candidate.clone();
    }
}

fn advance_monotonic_opt_timestamp(slot: &mut Option<Timestamp>, candidate: &Timestamp) {
    match slot {
        Some(existing) => advance_monotonic_timestamp(existing, candidate),
        None => *slot = Some(candidate.clone()),
    }
}

pub(crate) fn enforce_live_byte_budget(live: &mut MonitorLive) {
    loop {
        let len = serde_json::to_vec(live)
            .map(|b| (b.len() as u64).saturating_add(1))
            .unwrap_or(u64::MAX);
        if len <= MAX_MONITOR_LIVE_BYTES {
            break;
        }
        if !live.recent_events.is_empty() {
            live.recent_events.remove(0);
            live.truncated_events = live.truncated_events.saturating_add(1);
        } else if live.active_step.is_some() {
            live.active_step = None;
        } else {
            break;
        }
    }
}

/// Queries a unified, vendor-neutral, strictly read-only snapshot of runs under `base_path`.
///
/// Works without `CODEX_THREAD_ID`, never reads user configuration, and never creates or modifies
/// any files or directories.
pub fn query_monitor_snapshot(
    base_path: &Path,
    limit: usize,
) -> Result<MonitorSnapshot, ProtocolError> {
    let now_secs = current_utc_unix_secs().unwrap_or(SYNTHETIC_FALLBACK_UNIX_SECS);
    query_monitor_snapshot_at(base_path, limit, now_secs)
}

pub fn query_monitor_snapshot_at(
    base_path: &Path,
    limit: usize,
    now_unix_secs: u64,
) -> Result<MonitorSnapshot, ProtocolError> {
    let effective_limit = if limit == 0 {
        DEFAULT_MONITOR_SNAPSHOT_LIMIT
    } else {
        limit.min(MAX_MONITOR_SNAPSHOT_LIMIT)
    };
    let generated_at = format_utc_rfc3339(now_unix_secs)?;

    let store_exists = verify_monitor_query_base_path(base_path)?;
    if !store_exists {
        return Ok(MonitorSnapshot {
            schema: MONITOR_SNAPSHOT_SCHEMA.to_string(),
            generated_at,
            store_exists: false,
            has_inconsistent: false,
            total_runs: 0,
            pending_runs: 0,
            completed_runs: 0,
            limit: effective_limit,
            truncated: false,
            omitted_runs: 0,
            last_preflight_error: None,
            runs: Vec::new(),
        });
    }

    let inspections = list_all_runs(base_path)?.unwrap_or_default();

    struct DerivedCandidate {
        run_key: String,
        valid_run_id: Option<RunId>,
        created_at_unix: Option<i64>,
        created_at_str: Option<String>,
        delivered_at_str: Option<String>,
        claimed_at_str: Option<String>,
        resolved_at_str: Option<String>,
        acknowledged_at_str: Option<String>,
        run_record: Option<RunRecord>,
        delivery_record: Option<DeliveryRecord>,
        status: crate::query::RunStatus,
    }

    let mut pending_candidates: Vec<DerivedCandidate> = Vec::new();
    let mut completed_candidates: Vec<DerivedCandidate> = Vec::new();
    let mut has_inconsistent = false;
    let mut latest_created_unix: Option<i64> = None;

    for raw in inspections {
        let run_record = match &raw.run {
            RecordSlot::Present(r) => Some(r.clone()),
            _ => None,
        };
        let delivery_record = match &raw.delivery {
            RecordSlot::Present(d) => Some(d.clone()),
            _ => None,
        };
        let claim_record: Option<&ClaimRecord> = match &raw.claim {
            RecordSlot::Present(c) => Some(c),
            _ => None,
        };
        let resolution_record: Option<&ResolutionRecord> = match &raw.resolution {
            RecordSlot::Present(res) => Some(res),
            _ => None,
        };
        let ack_record: Option<&AckRecord> = match &raw.ack {
            RecordSlot::Present(a) => Some(a),
            _ => None,
        };

        let created_at_str = run_record
            .as_ref()
            .map(|r| r.created_at.as_str().to_string());
        let created_at_unix = created_at_str.as_deref().and_then(parse_rfc3339_unix_secs);
        if let Some(ts) = created_at_unix {
            latest_created_unix = Some(match latest_created_unix {
                Some(prev) => prev.max(ts),
                None => ts,
            });
        }
        let delivered_at_str = delivery_record
            .as_ref()
            .map(|d| d.delivered_at.as_str().to_string());
        let claimed_at_str = claim_record.map(|c| c.claimed_at.as_str().to_string());
        let resolved_at_str = resolution_record.map(|r| r.resolved_at.as_str().to_string());
        let acknowledged_at_str = ack_record.map(|a| a.acknowledged_at.as_str().to_string());
        let valid_run_id = raw.valid_run_id.clone();
        let run_key = raw.run_key.clone();

        let status = derive_run_status(raw);
        if status.state == RunState::Inconsistent {
            has_inconsistent = true;
        }

        let cand = DerivedCandidate {
            run_key,
            valid_run_id,
            created_at_unix,
            created_at_str,
            delivered_at_str,
            claimed_at_str,
            resolved_at_str,
            acknowledged_at_str,
            run_record,
            delivery_record,
            status,
        };

        if cand.status.state.is_pending() {
            pending_candidates.push(cand);
        } else {
            completed_candidates.push(cand);
        }
    }

    let cmp_desc = |a: &DerivedCandidate, b: &DerivedCandidate| {
        b.created_at_unix
            .cmp(&a.created_at_unix)
            .then_with(|| b.run_key.cmp(&a.run_key))
    };
    pending_candidates.sort_by(cmp_desc);
    completed_candidates.sort_by(cmp_desc);

    let pending_runs = pending_candidates.len();
    let completed_runs = completed_candidates.len();
    let total_runs = pending_runs + completed_runs;

    let mut selected: Vec<DerivedCandidate> = Vec::with_capacity(total_runs.min(effective_limit));
    for cand in pending_candidates.into_iter().take(effective_limit) {
        selected.push(cand);
    }
    let remaining_slots = effective_limit.saturating_sub(selected.len());
    for cand in completed_candidates.into_iter().take(remaining_slots) {
        selected.push(cand);
    }

    let truncated = total_runs > selected.len();
    let omitted_runs = total_runs.saturating_sub(selected.len());

    let mut runs = Vec::with_capacity(selected.len());
    let mut invalid_run_seq: usize = 0;
    let mut redacted_run_seq: usize = 0;
    for mut cand in selected {
        let sidecar = match &cand.valid_run_id {
            Some(run_id) => read_monitor_sidecar_readonly(base_path, run_id),
            None => LoadedMonitorSidecar::empty(),
        };

        // Race-safe liveness probe for `Created` runs: if `alive.lock` is openable (stale),
        // re-check formal disk state before classifying as interrupted so a concurrent delivery
        // write right before lock cleanup never causes a false interruption warning.
        let mut liveness = sidecar.liveness;
        if cand.status.state == RunState::Created
            && liveness == LivenessState::StaleLock
            && let Some(run_id) = &cand.valid_run_id
            && let Ok(fresh_raw) = inspect_run_by_id(base_path, run_id)
        {
            let fresh_run = match &fresh_raw.run {
                RecordSlot::Present(r) => Some(r.clone()),
                _ => None,
            };
            let fresh_delivery = match &fresh_raw.delivery {
                RecordSlot::Present(d) => Some(d.clone()),
                _ => None,
            };
            let fresh_claim_at = match &fresh_raw.claim {
                RecordSlot::Present(c) => Some(c.claimed_at.as_str().to_string()),
                _ => None,
            };
            let fresh_resolved_at = match &fresh_raw.resolution {
                RecordSlot::Present(r) => Some(r.resolved_at.as_str().to_string()),
                _ => None,
            };
            let fresh_ack_at = match &fresh_raw.ack {
                RecordSlot::Present(a) => Some(a.acknowledged_at.as_str().to_string()),
                _ => None,
            };
            let fresh_status = derive_run_status(fresh_raw);
            if fresh_status.state != RunState::Created {
                cand.run_record = fresh_run;
                cand.delivery_record = fresh_delivery;
                cand.delivered_at_str = cand
                    .delivery_record
                    .as_ref()
                    .map(|d| d.delivered_at.as_str().to_string());
                cand.claimed_at_str = fresh_claim_at;
                cand.resolved_at_str = fresh_resolved_at;
                cand.acknowledged_at_str = fresh_ack_at;
                if fresh_status.state == RunState::Inconsistent {
                    has_inconsistent = true;
                }
                cand.status = fresh_status;
            } else {
                // Re-probe lock after re-verifying formal state is still Created.
                liveness = probe_alive_lock(base_path, run_id);
            }
        }

        let notification = match (
            cand.valid_run_id.as_ref(),
            cand.run_record.as_ref(),
            cand.delivery_record.as_ref(),
        ) {
            (Some(run_id), Some(run_rec), Some(del_rec)) => {
                inspect_notification_summary(base_path, run_id, run_rec, del_rec)
            }
            _ => None,
        };

        let delivery_summary = match (cand.run_record.as_ref(), cand.delivery_record.as_ref()) {
            (Some(run_rec), Some(del_rec)) if cand.status.state != RunState::Inconsistent => Some(
                inspect_trusted_delivery_summary(base_path, run_rec, del_rec),
            ),
            _ => None,
        };

        let is_simulation = cand
            .status
            .task_id
            .as_ref()
            .is_some_and(|t| t.as_str() == SIMULATED_TASK_ID);
        let (source, mode) = if let Some(meta) = &sidecar.meta {
            ("monitored".to_string(), meta.mode.clone())
        } else if is_simulation {
            ("simulation".to_string(), "simulation".to_string())
        } else {
            ("formal_only".to_string(), "unknown".to_string())
        };

        let live_ref = sidecar.live.as_ref();
        let meta_ref = sidecar.meta.as_ref();

        let (display_status, next_actor, status_note, silent_secs) = derive_display_status(
            &cand.status,
            liveness,
            meta_ref,
            live_ref,
            cand.created_at_unix,
            now_unix_secs,
        );

        let resolution_decision = cand
            .status
            .resolution_decision
            .map(|d| d.as_str().to_string());
        let resolution_note = cand.status.resolution_decision.map(|decision| {
            let is_completed = cand.status.state == RunState::Completed;
            safe_resolution_note(decision, is_completed).to_string()
        });

        // For non-Created formal states, provisional live stage/active_step should not mislead.
        let stage = live_ref.map(|l| l.stage);
        let stage_label = stage.map(|s| s.human_label().to_string());
        let active_step =
            if cand.status.state == RunState::Created && liveness == LivenessState::LockHeld {
                live_ref.and_then(|l| l.active_step.clone())
            } else {
                None
            };

        let display_run_id = if cand.valid_run_id.is_some() && is_safe_display_run_id(&cand.run_key)
        {
            cand.run_key.clone()
        } else if cand.valid_run_id.is_some() {
            redacted_run_seq = redacted_run_seq.saturating_add(1);
            format!("[redacted-run-id-{redacted_run_seq}]")
        } else {
            invalid_run_seq = invalid_run_seq.saturating_add(1);
            format!("[invalid-run-id-{invalid_run_seq}]")
        };

        runs.push(MonitorRunView {
            run_id: display_run_id,
            source,
            mode,
            formal_state: cand.status.state.as_str().to_string(),
            display_status,
            next_actor,
            verify_ack_only: cand.status.verify_ack_only,
            status_note,
            orchestrator: meta_ref.map(|m| m.orchestrator.clone()),
            executor: meta_ref.map(|m| m.executor.clone()),
            workspace_label: meta_ref.and_then(|m| m.workspace_label.clone()),
            task_code: meta_ref.and_then(|m| m.task_code.clone()),
            task_title: meta_ref.and_then(|m| m.task_title.clone()),
            allowed_count: meta_ref.and_then(|m| m.allowed_count),
            allowed_preview: meta_ref
                .map(|m| m.allowed_preview.clone())
                .unwrap_or_default(),
            timeout_secs: meta_ref.and_then(|m| m.timeout_secs),
            stage,
            stage_label,
            liveness,
            silent_secs,
            created_at: cand.created_at_str,
            delivered_at: cand.delivered_at_str,
            claimed_at: cand.claimed_at_str,
            resolved_at: cand.resolved_at_str,
            acknowledged_at: cand.acknowledged_at_str,
            updated_at: live_ref.map(|l| l.updated_at.as_str().to_string()),
            last_event_at: live_ref
                .and_then(|l| l.last_event_at.as_ref().map(|t| t.as_str().to_string())),
            delivery_outcome: cand.status.delivery_outcome.map(|o| o.as_str().to_string()),
            resolution_decision,
            resolution_note,
            notification,
            delivery_summary,
            observed_steps: live_ref.map_or(0, |l| l.observed_steps),
            active_step,
            recent_events: live_ref
                .map(|l| l.recent_events.clone())
                .unwrap_or_default(),
            truncated_events: live_ref.map_or(0, |l| l.truncated_events),
            dropped_events: live_ref.map_or(0, |l| l.dropped_events),
            sidecar_degraded: sidecar.degraded,
            issue_count: cand.status.issues.len(),
        });
    }

    let last_preflight_error = read_last_preflight_error_readonly(base_path).filter(|err| {
        let Some(err_unix) = parse_rfc3339_unix_secs(err.at.as_str()) else {
            return false;
        };
        let now_i64 = i64::try_from(now_unix_secs).unwrap_or(i64::MAX);
        let age = now_i64.saturating_sub(err_unix);
        let within_window = (0..=PREFLIGHT_ERROR_WINDOW_SECS).contains(&age);
        let newer_than_latest_run = latest_created_unix.is_none_or(|latest| err_unix > latest);
        within_window && newer_than_latest_run
    });

    Ok(MonitorSnapshot {
        schema: MONITOR_SNAPSHOT_SCHEMA.to_string(),
        generated_at,
        store_exists: true,
        has_inconsistent,
        total_runs,
        pending_runs,
        completed_runs,
        limit: effective_limit,
        truncated,
        omitted_runs,
        last_preflight_error,
        runs,
    })
}

fn derive_display_status(
    status: &crate::query::RunStatus,
    liveness: LivenessState,
    meta: Option<&MonitorMeta>,
    live: Option<&MonitorLive>,
    created_at_unix: Option<i64>,
    now_unix_secs: u64,
) -> (DisplayStatus, NextActor, String, Option<u64>) {
    match status.state {
        RunState::Inconsistent => (
            DisplayStatus::Inconsistent,
            NextActor::Human,
            "Formal protocol records are inconsistent; inspect manually (automatic repair disabled)."
                .to_string(),
            None,
        ),
        RunState::Completed => match status.resolution_decision {
            Some(ResolutionDecision::Accepted) => (
                DisplayStatus::CompletedAccepted,
                NextActor::None,
                safe_resolution_note(ResolutionDecision::Accepted, true).to_string(),
                None,
            ),
            Some(ResolutionDecision::Rejected) => (
                DisplayStatus::CompletedRejected,
                NextActor::None,
                safe_resolution_note(ResolutionDecision::Rejected, true).to_string(),
                None,
            ),
            Some(ResolutionDecision::FailureExplained) => (
                DisplayStatus::CompletedFailureExplained,
                NextActor::None,
                safe_resolution_note(ResolutionDecision::FailureExplained, true).to_string(),
                None,
            ),
            None => (
                DisplayStatus::Inconsistent,
                NextActor::Human,
                "Completed run missing resolution decision; inspect formal records.".to_string(),
                None,
            ),
        },
        RunState::AckPending => (
            DisplayStatus::AckPending,
            NextActor::Orchestrator,
            "Resolution is persisted; verify and record ACK only (do not re-review).".to_string(),
            None,
        ),
        RunState::ReviewClaimed => (
            DisplayStatus::ReviewClaimed,
            NextActor::Orchestrator,
            "Claimed by origin thread; independent review in progress.".to_string(),
            None,
        ),
        RunState::ExplanationClaimed => (
            DisplayStatus::ExplanationClaimed,
            NextActor::Orchestrator,
            "Claimed by origin thread; failure explanation in progress.".to_string(),
            None,
        ),
        RunState::AwaitingReview => (
            DisplayStatus::AwaitingReview,
            NextActor::Orchestrator,
            "Delivery recorded; awaiting exclusive claim and independent review in original session."
                .to_string(),
            None,
        ),
        RunState::AwaitingExplanation => (
            DisplayStatus::AwaitingExplanation,
            NextActor::Orchestrator,
            "Failure delivery recorded; awaiting exclusive claim and explanation in original session."
                .to_string(),
            None,
        ),
        RunState::Created => match liveness {
            LivenessState::LockHeld => {
                let ref_unix = live
                    .and_then(|l| l.last_event_at.as_ref().or(Some(&l.updated_at)))
                    .and_then(|t| parse_rfc3339_unix_secs(t.as_str()))
                    .or_else(|| meta.and_then(|m| parse_rfc3339_unix_secs(m.started_at.as_str())))
                    .or(created_at_unix);
                let silent = ref_unix.map(|ts| {
                    let now_i64 = i64::try_from(now_unix_secs).unwrap_or(i64::MAX);
                    u64::try_from(now_i64.saturating_sub(ts).max(0)).unwrap_or(u64::MAX)
                });
                let stage = live.map(|l| l.stage);
                let next_actor = match stage {
                    Some(MonitorStage::Executing) => NextActor::Executor,
                    Some(
                        MonitorStage::Starting
                        | MonitorStage::VerifyingWorktree
                        | MonitorStage::RecordingDelivery
                        | MonitorStage::Notifying,
                    ) => NextActor::Host,
                    _ => NextActor::Unknown,
                };
                let stage_phrase = match stage {
                    Some(s) => s.human_label(),
                    None => "Stage unknown (no valid live sidecar)",
                };
                if let Some(secs) = silent
                    && secs >= SILENCE_THRESHOLD_SECS
                {
                    (
                        DisplayStatus::RunningSilent,
                        next_actor,
                        format!(
                            "Dispatch lock held; {stage_phrase}; no new event for {secs}s (lock confirms dispatcher only, not executor activity)."
                        ),
                        Some(secs),
                    )
                } else {
                    (
                        DisplayStatus::Running,
                        next_actor,
                        format!(
                            "Dispatch lock held; {stage_phrase} (lock confirms dispatcher only, not executor activity)."
                        ),
                        silent,
                    )
                }
            }
            LivenessState::StaleLock => (
                DisplayStatus::Interrupted,
                NextActor::Human,
                "Dispatch lock was released before formal delivery was recorded; check the original session and persisted state first (do not auto-redispatch)."
                    .to_string(),
                None,
            ),
            LivenessState::NotObserved => (
                DisplayStatus::CreatedUnknown,
                NextActor::Unknown,
                "Formal run created without active observation lock; live execution state unknown."
                    .to_string(),
                None,
            ),
            LivenessState::Unknown => (
                DisplayStatus::CreatedUnknown,
                NextActor::Unknown,
                "Observation lock probe returned unknown status; check formal records directly."
                    .to_string(),
                None,
            ),
        },
    }
}

fn safe_resolution_note(decision: ResolutionDecision, completed: bool) -> &'static str {
    match (decision, completed) {
        (ResolutionDecision::Accepted, true) => {
            "Accepted and acknowledged (handled; does not imply merged or committed)."
        }
        (ResolutionDecision::Accepted, false) => {
            "Accepted decision persisted; ACK pending (verify ACK only; does not imply merged)."
        }
        (ResolutionDecision::Rejected, true) => {
            "Rejected and acknowledged (handled; delivery not accepted or merged)."
        }
        (ResolutionDecision::Rejected, false) => {
            "Rejected decision persisted; ACK pending (verify ACK only; do not re-review)."
        }
        (ResolutionDecision::FailureExplained, true) => {
            "Failure explained and acknowledged (handled; no accepted delivery)."
        }
        (ResolutionDecision::FailureExplained, false) => {
            "Failure explanation persisted; ACK pending (verify ACK only; do not re-review)."
        }
    }
}

fn inspect_notification_summary(
    base_path: &Path,
    run_id: &RunId,
    run: &RunRecord,
    delivery: &DeliveryRecord,
) -> Option<NotificationSummary> {
    let loaded = match load_notification_records(base_path, run_id) {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            if run.task_id.as_str() == SIMULATED_TASK_ID {
                return None;
            }
            return Some(NotificationSummary {
                status: NotificationDisplayStatus::MissingUnknown,
                binding_valid: true,
                reason_code: None,
                uncertain_reason: None,
                detail_code: Some("missing_intent".to_string()),
            });
        }
        Err(_) => {
            return Some(NotificationSummary {
                status: NotificationDisplayStatus::Conflict,
                binding_valid: false,
                reason_code: None,
                uncertain_reason: None,
                detail_code: Some("corrupt_notification".to_string()),
            });
        }
    };

    if loaded.intent.validate_against(run, delivery).is_err() {
        return Some(NotificationSummary {
            status: NotificationDisplayStatus::Conflict,
            binding_valid: false,
            reason_code: None,
            uncertain_reason: None,
            detail_code: Some("intent_binding_mismatch".to_string()),
        });
    }

    if let Some(conflict) = &loaded.receipt_conflict {
        let valid_conflict = loaded
            .receipt_digest
            .as_ref()
            .is_some_and(|digest| conflict.validate_against(&loaded.intent, digest).is_ok());
        return Some(NotificationSummary {
            status: NotificationDisplayStatus::Conflict,
            binding_valid: valid_conflict,
            reason_code: Some(conflict.observed_reason_code.as_str().to_string()),
            uncertain_reason: conflict
                .observed_uncertain_reason
                .map(|r| r.as_str().to_string()),
            detail_code: Some(if valid_conflict {
                "receipt_conflict".to_string()
            } else {
                "conflict_binding_mismatch".to_string()
            }),
        });
    }

    let Some(receipt) = &loaded.receipt else {
        return Some(NotificationSummary {
            status: NotificationDisplayStatus::MissingUnknown,
            binding_valid: true,
            reason_code: None,
            uncertain_reason: None,
            detail_code: Some("missing_receipt".to_string()),
        });
    };

    if receipt.validate_against(&loaded.intent).is_err() {
        return Some(NotificationSummary {
            status: NotificationDisplayStatus::Conflict,
            binding_valid: false,
            reason_code: None,
            uncertain_reason: None,
            detail_code: Some("receipt_binding_mismatch".to_string()),
        });
    }

    let status = match receipt.status {
        NotificationReceiptStatus::Accepted => NotificationDisplayStatus::Accepted,
        NotificationReceiptStatus::Rejected => NotificationDisplayStatus::Rejected,
        NotificationReceiptStatus::Uncertain => NotificationDisplayStatus::Uncertain,
    };

    Some(NotificationSummary {
        status,
        binding_valid: true,
        reason_code: Some(receipt.reason_code.as_str().to_string()),
        uncertain_reason: receipt.uncertain_reason.map(|r| r.as_str().to_string()),
        detail_code: None,
    })
}

fn inspect_trusted_delivery_summary(
    base_path: &Path,
    run: &RunRecord,
    delivery: &DeliveryRecord,
) -> TrustedDeliverySummary {
    let invalid = TrustedDeliverySummary {
        verified: false,
        changed_file_count: None,
        changed_files_preview: Vec::new(),
        changed_files_truncated: false,
        failure_stage: None,
        failure_code: None,
        command_count: None,
        has_unknown_exit_code: None,
        file_mutation_after_last_command: None,
    };

    let Ok((artifact, _digest)) = load_strict_verified_artifact(base_path, run, delivery) else {
        return invalid;
    };

    let mut summary = TrustedDeliverySummary {
        verified: true,
        ..invalid
    };

    match (delivery.outcome, artifact.payload) {
        (DeliveryOutcome::Success, ArtifactPayload::Development(sub)) => {
            populate_verified_development_success(&sub, &mut summary);
        }
        (DeliveryOutcome::Failure, ArtifactPayload::Development(sub)) => {
            if let Some(details) = sub.failure_details {
                if is_valid_safe_code(&details.stage, MAX_LABEL_BYTES) {
                    summary.failure_stage = Some(details.stage);
                }
                if let Some(code) = details.detail_code
                    && is_valid_safe_code(&code, MAX_LABEL_BYTES)
                {
                    summary.failure_code = Some(code);
                }
            }
            if summary.failure_code.is_none()
                && let Some(code) = sub.failure
                && is_valid_safe_code(&code, MAX_LABEL_BYTES)
            {
                summary.failure_code = Some(code);
            }
        }
        (DeliveryOutcome::Failure, ArtifactPayload::ExecutionFailure(fail)) => {
            if is_valid_safe_code(&fail.stage, MAX_LABEL_BYTES) {
                summary.failure_stage = Some(fail.stage);
            }
            let norm_code = fail.error_code.to_ascii_lowercase();
            if is_valid_safe_code(&norm_code, MAX_LABEL_BYTES) {
                summary.failure_code = Some(norm_code);
            }
        }
        _ => {}
    }

    summary
}

#[cfg(windows)]
fn populate_verified_development_success(sub: &Submission, out: &mut TrustedDeliverySummary) {
    use crate::native::worktree::{ParsedWorktreeSummary, parse_worktree_summary};
    let Some(proposal) = &sub.proposal else {
        return;
    };
    match parse_worktree_summary(&proposal.text) {
        Ok(ParsedWorktreeSummary::V2(v2)) => {
            let safe_paths: Vec<String> = v2
                .changes
                .iter()
                .map(|c| c.path.as_str())
                .filter(|p| is_safe_relative_path(p))
                .map(str::to_string)
                .collect();
            out.changed_file_count = Some(v2.changes.len());
            out.changed_files_truncated = v2.changes.len() > MAX_CHANGED_FILES_PREVIEW;
            out.changed_files_preview = safe_paths
                .into_iter()
                .take(MAX_CHANGED_FILES_PREVIEW)
                .collect();
            out.command_count = Some(v2.native_observation.total_command_steps);
            out.has_unknown_exit_code = Some(v2.native_observation.has_unknown_exit_code);
            out.file_mutation_after_last_command =
                Some(v2.native_observation.file_mutation_after_last_command);
        }
        Ok(ParsedWorktreeSummary::V1(v1)) => {
            let safe_paths: Vec<String> = v1
                .changes
                .iter()
                .map(|c| c.path.as_str())
                .filter(|p| is_safe_relative_path(p))
                .map(str::to_string)
                .collect();
            out.changed_file_count = Some(v1.changes.len());
            out.changed_files_truncated = v1.changes.len() > MAX_CHANGED_FILES_PREVIEW;
            out.changed_files_preview = safe_paths
                .into_iter()
                .take(MAX_CHANGED_FILES_PREVIEW)
                .collect();
        }
        Err(_) => {}
    }
}

#[cfg(not(windows))]
fn populate_verified_development_success(sub: &Submission, out: &mut TrustedDeliverySummary) {
    let Some(proposal) = &sub.proposal else {
        return;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&proposal.text) else {
        return;
    };
    let Some(schema) = val.get("schema").and_then(serde_json::Value::as_str) else {
        return;
    };
    if schema != "pairtern.worktree.summary.v1" && schema != "pairtern.worktree.summary.v2" {
        return;
    }
    if let Some(changes) = val.get("changes").and_then(serde_json::Value::as_array) {
        let safe_paths: Vec<String> = changes
            .iter()
            .filter_map(|c| c.get("path").and_then(serde_json::Value::as_str))
            .filter(|p| is_safe_relative_path(p))
            .map(str::to_string)
            .collect();
        out.changed_file_count = Some(changes.len());
        out.changed_files_truncated = changes.len() > MAX_CHANGED_FILES_PREVIEW;
        out.changed_files_preview = safe_paths
            .into_iter()
            .take(MAX_CHANGED_FILES_PREVIEW)
            .collect();
    }
    if schema == "pairtern.worktree.summary.v2"
        && let Some(obs) = val.get("native_observation")
    {
        out.command_count = obs
            .get("total_command_steps")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| usize::try_from(v).ok());
        out.has_unknown_exit_code = obs
            .get("has_unknown_exit_code")
            .and_then(serde_json::Value::as_bool);
        out.file_mutation_after_last_command = obs
            .get("file_mutation_after_last_command")
            .and_then(serde_json::Value::as_bool);
    }
}

fn is_control_or_bidi(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
        )
}

fn contains_uuid_pattern(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < 36 {
        return false;
    }
    for start in 0..=bytes.len() - 36 {
        let w = &bytes[start..start + 36];
        if w[8] == b'-'
            && w[13] == b'-'
            && w[18] == b'-'
            && w[23] == b'-'
            && w[0..8].iter().all(u8::is_ascii_hexdigit)
            && w[9..13].iter().all(u8::is_ascii_hexdigit)
            && w[14..18].iter().all(u8::is_ascii_hexdigit)
            && w[19..23].iter().all(u8::is_ascii_hexdigit)
            && w[24..36].iter().all(u8::is_ascii_hexdigit)
        {
            return true;
        }
    }
    false
}

fn contains_embedded_jwt(s: &str) -> bool {
    let mut rest = s;
    while let Some(pos) = rest.find("eyJ") {
        let candidate = &rest[pos..];
        let token_len = candidate
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
            .count();
        let token = &candidate[..token_len];
        if token.len() >= 20 && token.bytes().filter(|&b| b == b'.').count() == 2 {
            return true;
        }
        rest = &candidate[3..];
    }
    false
}

fn contains_unsafe_path_pattern(s: &str) -> bool {
    if s.contains('\\') || s.contains("../") || s.contains("~/") {
        return true;
    }
    let lower = s.to_ascii_lowercase();
    if lower.contains("file://") {
        return true;
    }
    let bytes = s.as_bytes();
    if bytes.len() >= 3 {
        for i in 0..=bytes.len() - 3 {
            if bytes[i].is_ascii_alphabetic()
                && bytes[i + 1] == b':'
                && bytes[i + 2] == b'/'
                && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            {
                return true;
            }
        }
    }
    for tok in s.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '(' | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '"'
                    | '\''
                    | ','
                    | ';'
                    | ':'
                    | '，'
                    | '。'
                    | '（'
                    | '）'
                    | '【'
                    | '】'
            )
    }) {
        if let Some(rest) = tok.strip_prefix('/')
            && rest.contains('/')
        {
            return true;
        }
    }
    false
}

pub fn is_valid_task_code(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_TASK_CODE_BYTES {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return false;
    }
    // Only the fixed business prefix overlaps the sensitive "sk-" marker.
    // Keep the entire suffix and all other monitor fields under the original checks.
    let label = s.strip_prefix("TASK-").unwrap_or(s);
    !contains_secret_pattern(label) && !contains_uuid_pattern(s) && !contains_embedded_jwt(s)
}

pub fn is_valid_task_title(s: &str) -> bool {
    if s.is_empty()
        || s.len() > MAX_TASK_TITLE_BYTES
        || s.chars().count() > MAX_TASK_TITLE_CHARS
        || s != s.trim()
        || s.trim().is_empty()
        || s.chars().any(is_control_or_bidi)
    {
        return false;
    }
    !contains_secret_pattern(s)
        && !contains_uuid_pattern(s)
        && !contains_embedded_jwt(s)
        && !contains_unsafe_path_pattern(s)
}

pub(crate) fn contains_secret_pattern(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    for needle in [
        "sk-",
        "sk_live_",
        "sk_test_",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "aiza",
        "ya29.",
        "-----begin",
        "bearer",
        "akia",
        "asia",
    ] {
        if lower.contains(needle) {
            return true;
        }
    }
    for tok in text.split_whitespace() {
        if is_secret_label(tok) || is_secret_token(tok) {
            return true;
        }
    }
    false
}

pub fn is_valid_step_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_STEP_ID_BYTES
        && s == s.trim()
        && !s.chars().any(is_control_or_bidi)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && !contains_secret_pattern(s)
}

pub fn is_safe_display_run_id(raw: &str) -> bool {
    validate_run_id(raw).is_ok()
        && !raw.chars().any(is_control_or_bidi)
        && !contains_secret_pattern(raw)
}

fn is_safe_redacted_placeholder(raw: &str) -> bool {
    for prefix in ["[invalid-run-id-", "[redacted-run-id-"] {
        if let Some(rest) = raw.strip_prefix(prefix)
            && let Some(num) = rest.strip_suffix(']')
            && !num.is_empty()
            && num.bytes().all(|b| b.is_ascii_digit())
        {
            return true;
        }
    }
    false
}

fn safe_cli_run_id(raw: &str) -> String {
    if is_safe_display_run_id(raw) || is_safe_redacted_placeholder(raw) {
        raw.to_string()
    } else {
        "[redacted-run-id]".to_string()
    }
}

fn strip_ansi_and_controls(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            out.push(' ');
            continue;
        }
        if is_control_or_bidi(ch) {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

pub fn sanitize_event_summary(raw: &str) -> String {
    let stripped = strip_ansi_and_controls(raw);
    let (redacted, _) = redact_and_normalize_text(&stripped, false);
    let clean = if redacted.is_empty() || contains_secret_pattern(&redacted) {
        "Activity".to_string()
    } else {
        redacted
    };
    let (bounded, _) = truncate_utf8_with_ellipsis(&clean, MAX_EVENT_SUMMARY_BYTES);
    if bounded.trim().is_empty() {
        "Activity".to_string()
    } else {
        bounded
    }
}

pub fn is_valid_event_summary(s: &str) -> bool {
    !s.trim().is_empty()
        && s.len() <= MAX_EVENT_SUMMARY_BYTES
        && !s.chars().any(is_control_or_bidi)
        && !contains_secret_pattern(s)
}

pub fn sanitize_safe_label(raw: &str, max_bytes: usize) -> String {
    let stripped = strip_ansi_and_controls(raw);
    let (redacted, _) = redact_and_normalize_text(&stripped, false);
    if redacted.is_empty() || redacted.contains("[REDACTED]") || contains_secret_pattern(&redacted)
    {
        return "unknown".to_string();
    }
    let (bounded, _) = truncate_utf8_with_ellipsis(&redacted, max_bytes);
    let trimmed = bounded.trim();
    if trimmed.is_empty() {
        "unknown".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn is_valid_safe_label(s: &str, max_bytes: usize) -> bool {
    !s.is_empty()
        && s.len() <= max_bytes
        && s == s.trim()
        && !s.chars().any(is_control_or_bidi)
        && !contains_secret_pattern(s)
}

pub fn sanitize_safe_code(raw: &str, max_bytes: usize, fallback: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    if is_valid_safe_code(&lower, max_bytes) {
        lower
    } else {
        fallback.to_string()
    }
}

pub fn is_valid_safe_code(s: &str, max_bytes: usize) -> bool {
    !s.is_empty()
        && s.len() <= max_bytes
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
        && (s.as_bytes()[0].is_ascii_lowercase() || s.as_bytes()[0].is_ascii_digit())
}

pub fn is_safe_workspace_label(s: &str) -> bool {
    if s.is_empty()
        || s.len() > MAX_WORKSPACE_LABEL_BYTES
        || s != s.trim()
        || s == "."
        || s == ".."
        || s.ends_with('.')
        || s.contains('/')
        || s.contains('\\')
        || s.contains(':')
        || s.chars().any(is_control_or_bidi)
        || s.chars()
            .any(|c| matches!(c, '*' | '?' | '"' | '<' | '>' | '|'))
        || contains_secret_pattern(s)
    {
        return false;
    }
    let stem = s.split('.').next().unwrap_or(s);
    !WINDOWS_RESERVED_NAMES
        .iter()
        .any(|r| stem.eq_ignore_ascii_case(r))
}

pub fn extract_safe_workspace_label(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    is_safe_workspace_label(name).then(|| name.to_string())
}

pub fn is_safe_relative_path(path: &str) -> bool {
    if path.is_empty()
        || path.len() > MAX_REL_PATH_BYTES
        || path.trim().is_empty()
        || path != path.trim()
        || path.chars().any(is_control_or_bidi)
        || path.contains('\\')
        || path.contains(':')
        || path.starts_with('/')
        || path.ends_with('/')
        || path
            .chars()
            .any(|c| matches!(c, '*' | '?' | '"' | '<' | '>' | '|'))
        || contains_secret_pattern(path)
    {
        return false;
    }
    for segment in path.split('/') {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.eq_ignore_ascii_case(".git")
            || segment.ends_with('.')
            || segment.ends_with(' ')
        {
            return false;
        }
        let stem = segment.split('.').next().unwrap_or(segment);
        if WINDOWS_RESERVED_NAMES
            .iter()
            .any(|r| stem.eq_ignore_ascii_case(r))
        {
            return false;
        }
    }
    true
}

pub(crate) fn current_utc_timestamp() -> Timestamp {
    let secs = current_utc_unix_secs().unwrap_or(SYNTHETIC_FALLBACK_UNIX_SECS);
    format_utc_rfc3339(secs)
        .unwrap_or_else(|_| Timestamp::new("2026-04-01T00:00:00Z").expect("valid fallback ts"))
}

pub(crate) fn current_utc_unix_secs() -> Option<u64> {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    let days = i64::try_from(secs / 86_400).ok()?;
    let (year, _, _) = civil_from_days(days);
    (1970..=9999).contains(&year).then_some(secs)
}

pub(crate) fn format_utc_rfc3339(unix_secs: u64) -> Result<Timestamp, ProtocolError> {
    let days = (unix_secs / 86_400) as i64;
    let rem = unix_secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    let (year, month, day) = civil_from_days(days);
    Timestamp::new(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
    ))
}

pub fn parse_rfc3339_unix_secs(ts: &str) -> Option<i64> {
    let b = ts.as_bytes();
    if b.len() < 20 {
        return None;
    }
    if b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let year = parse_digits_i64(&b[0..4])?;
    let month = parse_digits_i64(&b[5..7])?;
    let day = parse_digits_i64(&b[8..10])?;
    let hour = parse_digits_i64(&b[11..13])?;
    let minute = parse_digits_i64(&b[14..16])?;
    let second = parse_digits_i64(&b[17..19])?;

    let mut idx = 19;
    if idx < b.len() && b[idx] == b'.' {
        idx += 1;
        while idx < b.len() && b[idx].is_ascii_digit() {
            idx += 1;
        }
    }
    if idx >= b.len() {
        return None;
    }
    let offset_secs: i64 = match b[idx] {
        b'Z' => {
            if idx + 1 != b.len() {
                return None;
            }
            0
        }
        b'+' | b'-' => {
            if idx + 6 != b.len() || b[idx + 3] != b':' {
                return None;
            }
            let tz_h = parse_digits_i64(&b[idx + 1..idx + 3])?;
            let tz_m = parse_digits_i64(&b[idx + 4..idx + 6])?;
            let mag = tz_h * 3600 + tz_m * 60;
            if b[idx] == b'+' { mag } else { -mag }
        }
        _ => return None,
    };

    let days = days_from_civil(year, month as u32, day as u32);
    let secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second)?
        .checked_sub(offset_secs)?;
    Some(secs)
}

fn parse_digits_i64(slice: &[u8]) -> Option<i64> {
    if slice.is_empty() || !slice.iter().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut acc = 0i64;
    for &b in slice {
        acc = acc * 10 + i64::from(b - b'0');
    }
    Some(acc)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

pub const CLI_MAX_RECENT_EVENTS: usize = 8;
pub const CLI_MAX_HISTORY_RUNS: usize = 5;

/// Renders a read-only bilingual (Chinese + English) terminal view frame for `pairtern monitor --cli`.
///
/// Displays the store root, 4-stage lifecycle (`建档→执行→原会话复核→结束`), primary Chinese status,
/// dynamic next actor, silence >= 90s non-failure note, interruption/ACK/notification/decision
/// safety boundaries, up to 8 most recent sanitized activity events, and up to 5 recent completed runs.
pub fn format_monitor_cli_frame(store_root: &Path, snapshot: &MonitorSnapshot) -> String {
    use std::fmt::Write as _;

    let safe_root = strip_ansi_and_controls(&store_root.display().to_string());
    let mut out = String::new();
    let _ = writeln!(
        out,
        "PairTern Monitor (read-only CLI) | PairTern 只读离线监视视图"
    );
    let _ = writeln!(out, "Store root / 存储根 : {safe_root}");
    let _ = writeln!(
        out,
        "Updated at / 更新于 : {} | total={} pending={} completed={} inconsistent={}",
        snapshot.generated_at,
        snapshot.total_runs,
        snapshot.pending_runs,
        snapshot.completed_runs,
        snapshot.has_inconsistent
    );
    let _ = writeln!(
        out,
        "流程总览            : 建档→执行→原会话复核→结束（通知非验收，裁决与合并整合分离）"
    );
    if !snapshot.store_exists {
        let _ = writeln!(
            out,
            "Store state / 目录  : 存储目录尚未创建（严格零写入 / directory does not exist yet; zero writes）。"
        );
    }
    if snapshot.truncated {
        let _ = writeln!(
            out,
            "Notice / 截断提示   : 展示 {} / {} 条（上限={}，省略={}；活跃待办优先 / pending prioritized）。",
            snapshot.runs.len(),
            snapshot.total_runs,
            snapshot.limit,
            snapshot.omitted_runs
        );
    }
    if let Some(err) = &snapshot.last_preflight_error {
        let label = err.label.as_deref().unwrap_or("-");
        let _ = writeln!(
            out,
            "Preflight / 预检提示: [{}] mode={} code={} label={}",
            err.at, err.mode, err.diagnostic_code, label
        );
    }

    let pending: Vec<&MonitorRunView> = snapshot
        .runs
        .iter()
        .filter(|r| r.formal_state != "completed")
        .collect();
    let history: Vec<&MonitorRunView> = snapshot
        .runs
        .iter()
        .filter(|r| r.formal_state == "completed")
        .take(CLI_MAX_HISTORY_RUNS)
        .collect();

    let _ = writeln!(
        out,
        "\n活跃与待处理 / Active & Pending ({}):",
        pending.len()
    );
    if pending.is_empty() {
        let _ = writeln!(out, "  (无 / none)");
    } else {
        for run in &pending {
            let safe_id = safe_cli_run_id(&run.run_id);
            let actors = format_actors(run);
            let next_actor_zh = format_next_actor_zh(run);
            let ws = run.workspace_label.as_deref().unwrap_or("-");
            let stage_str = run.stage.map_or("-", MonitorStage::as_str);
            let stage_zh = run.stage.map_or("未知阶段", MonitorStage::zh_label);
            let flow_zh = format_four_stage_flow_zh(run);
            let _ = writeln!(
                out,
                "  - {} [{}] 主状态={} | 当前责任方={} | status={} formal={} next_actor={} liveness={}",
                safe_id,
                run.mode,
                run.display_status.zh_label(),
                next_actor_zh,
                run.display_status.as_str(),
                run.formal_state,
                run.next_actor.as_str(),
                run.liveness.as_str()
            );
            let _ = writeln!(out, "    阶段流程: {flow_zh}");
            let _ = writeln!(
                out,
                "    参与方/actors={} workspace={} stage={}({}) 锁={} source={}",
                actors,
                ws,
                stage_str,
                stage_zh,
                run.liveness.zh_label(),
                run.source
            );
            let _ = writeln!(
                out,
                "    phases: created={} delivered={} claimed={} resolved={} ack={}",
                run.created_at.as_deref().unwrap_or("-"),
                run.delivered_at.as_deref().unwrap_or("-"),
                run.claimed_at.as_deref().unwrap_or("-"),
                run.resolved_at.as_deref().unwrap_or("-"),
                run.acknowledged_at.as_deref().unwrap_or("-"),
            );
            if let Some(silent) = run.silent_secs {
                if silent >= SILENCE_THRESHOLD_SECS {
                    let _ = writeln!(
                        out,
                        "    silent_secs={silent} | 静默提示: 已静默 {silent} 秒（静默≥90秒非失败，持锁仅确认调度端存活）"
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "    silent_secs={silent} | 静默提示: 已静默 {silent} 秒（正常等待中）"
                    );
                }
            }
            if run.display_status == DisplayStatus::Interrupted {
                let _ = writeln!(
                    out,
                    "    中断指引: 疑似中断，请先回到原会话核查已有记录与现场，中断勿重派。"
                );
            }
            if let Some(notif) = &run.notification {
                let _ = writeln!(
                    out,
                    "    通知/notification={} ({}) binding_valid={} reason={} detail={} | 通知非验收",
                    notif.status.as_str(),
                    notif.status.zh_label(),
                    notif.binding_valid,
                    notif.reason_code.as_deref().unwrap_or("-"),
                    notif.detail_code.as_deref().unwrap_or("-")
                );
            }
            if let Some(summary) = &run.delivery_summary {
                if summary.verified {
                    let changes = summary
                        .changed_file_count
                        .map_or("-".to_string(), |c| c.to_string());
                    let cmds = summary
                        .command_count
                        .map_or("-".to_string(), |c| c.to_string());
                    let fail = summary.failure_code.as_deref().unwrap_or("-");
                    let _ = writeln!(
                        out,
                        "    delivery: verified=true changes={} commands={} failure_code={}",
                        changes, cmds, fail
                    );
                } else {
                    let _ = writeln!(out, "    delivery: verified=false (untrusted/unavailable)");
                }
            }
            if run.verify_ack_only {
                let _ = writeln!(
                    out,
                    "    action: 待 ACK 不重审（仅核验并补录 ACK / verify ACK only; do not re-review）"
                );
            }
            if let Some(decision) = run.resolution_decision.as_deref() {
                let _ = writeln!(
                    out,
                    "    裁决说明: {}（裁决与合并整合分离）",
                    format_decision_zh(decision)
                );
            }
            if let Some(active) = &run.active_step {
                let _ = writeln!(out, "    active_step: {active}");
            }
            let _ = writeln!(out, "    note: {}", run.status_note);
        }
    }

    let focused_activity = pending
        .iter()
        .copied()
        .find(|r| !r.recent_events.is_empty())
        .or_else(|| snapshot.runs.iter().find(|r| !r.recent_events.is_empty()));

    let _ = writeln!(
        out,
        "\n近期活动 / Recent Activity (up to {CLI_MAX_RECENT_EVENTS}):"
    );
    match focused_activity {
        Some(run) => {
            let safe_id = safe_cli_run_id(&run.run_id);
            let _ = writeln!(
                out,
                "  run={} steps={} truncated={} dropped={} (临时观测/provisional)",
                safe_id, run.observed_steps, run.truncated_events, run.dropped_events
            );
            let total = run.recent_events.len();
            let start = total.saturating_sub(CLI_MAX_RECENT_EVENTS);
            for ev in &run.recent_events[start..] {
                match ev.exit_code {
                    Some(code) => {
                        let _ = writeln!(
                            out,
                            "    [{}] {:<15} {} (exit={})",
                            ev.at,
                            ev.kind.as_str(),
                            ev.summary,
                            code
                        );
                    }
                    None => {
                        let _ = writeln!(
                            out,
                            "    [{}] {:<15} {}",
                            ev.at,
                            ev.kind.as_str(),
                            ev.summary
                        );
                    }
                }
            }
        }
        None => {
            let _ = writeln!(out, "  (暂无实时观测活动 / no monitored live activity)");
        }
    }

    let _ = writeln!(
        out,
        "\n近期历史 / Recent History (up to {CLI_MAX_HISTORY_RUNS}):"
    );
    if history.is_empty() {
        let _ = writeln!(out, "  (无 / none)");
    } else {
        for run in &history {
            let safe_id = safe_cli_run_id(&run.run_id);
            let changes = run
                .delivery_summary
                .as_ref()
                .filter(|d| d.verified)
                .and_then(|d| d.changed_file_count)
                .map_or("-".to_string(), |c| c.to_string());
            let decision_str = run.resolution_decision.as_deref().unwrap_or("-");
            let decision_zh = format_decision_zh(decision_str);
            let _ = writeln!(
                out,
                "  - {} [{}] 主状态={} | 裁决={} | 责任方={} | status={} decision={} changes={} resolved={} ack={}",
                safe_id,
                run.mode,
                run.display_status.zh_label(),
                decision_zh,
                format_next_actor_zh(run),
                run.display_status.as_str(),
                decision_str,
                changes,
                run.resolved_at.as_deref().unwrap_or("-"),
                run.acknowledged_at.as_deref().unwrap_or("-")
            );
        }
    }

    let _ = writeln!(
        out,
        "\n每 2 秒只读刷新（Ctrl+C 退出）| Refreshing every 2s (read-only; Ctrl+C to exit). 通知非验收；裁决已接受/已处理与合并整合分离（Handled/accepted does not imply merged）。"
    );
    out
}

fn format_next_actor_zh(run: &MonitorRunView) -> String {
    match run.next_actor {
        NextActor::Executor => match &run.executor {
            Some(exec) => format!("执行端({})", exec.label),
            None => NextActor::Executor.zh_label().to_string(),
        },
        NextActor::Orchestrator => match &run.orchestrator {
            Some(orch) => format!("编排端({})", orch.label),
            None => NextActor::Orchestrator.zh_label().to_string(),
        },
        other => other.zh_label().to_string(),
    }
}

fn format_four_stage_flow_zh(run: &MonitorRunView) -> &'static str {
    match run.display_status {
        DisplayStatus::Running => match run.stage {
            Some(MonitorStage::VerifyingWorktree) => {
                "建档[完成]→执行[主机校验中]→原会话复核[待开始]→结束[待开始]"
            }
            Some(MonitorStage::RecordingDelivery) => {
                "建档[完成]→执行[记录交付中]→原会话复核[待开始]→结束[待开始]"
            }
            Some(MonitorStage::Notifying) => {
                "建档[完成]→执行[通知原会话中]→原会话复核[待开始]→结束[待开始]"
            }
            _ => "建档[完成]→执行[进行中]→原会话复核[待开始]→结束[待开始]",
        },
        DisplayStatus::RunningSilent => match run.stage {
            Some(MonitorStage::VerifyingWorktree) => {
                "建档[完成]→执行[主机校验静默≥90秒·非失败]→原会话复核[待开始]→结束[待开始]"
            }
            _ => "建档[完成]→执行[静默≥90秒·非失败]→原会话复核[待开始]→结束[待开始]",
        },
        DisplayStatus::Interrupted => {
            "建档[完成]→执行[疑似中断·勿重派]→原会话复核[先查现场]→结束[未完成]"
        }
        DisplayStatus::CreatedUnknown => {
            "建档[完成]→执行[状态未知]→原会话复核[待交付]→结束[待开始]"
        }
        DisplayStatus::AwaitingReview | DisplayStatus::AwaitingExplanation => {
            "建档[完成]→执行[已交付]→原会话复核[待认领]→结束[待开始]"
        }
        DisplayStatus::ReviewClaimed | DisplayStatus::ExplanationClaimed => {
            "建档[完成]→执行[已交付]→原会话复核[复核中]→结束[待开始]"
        }
        DisplayStatus::AckPending => {
            "建档[完成]→执行[已交付]→原会话复核[已裁决·待ACK不重审]→结束[待ACK]"
        }
        DisplayStatus::CompletedAccepted
        | DisplayStatus::CompletedRejected
        | DisplayStatus::CompletedFailureExplained => {
            "建档[完成]→执行[已交付]→原会话复核[已完成]→结束[已完成·未自动整合]"
        }
        DisplayStatus::Inconsistent => "建档→执行→原会话复核→结束[记录不一致·人工核查]",
    }
}

fn format_decision_zh(decision: &str) -> &'static str {
    match decision {
        "accepted" => "已接受（未自动合并/提交）",
        "rejected" => "已拒绝（未接受/未整合）",
        "failure_explained" => "失败已说明（无已接受交付）",
        _ => "未裁决",
    }
}

fn format_actors(run: &MonitorRunView) -> String {
    let orch = run
        .orchestrator
        .as_ref()
        .map_or("unknown".to_string(), |a| match &a.model {
            Some(m) => format!("{} ({m})", a.label),
            None => a.label.clone(),
        });
    let exec = run
        .executor
        .as_ref()
        .map_or("unknown".to_string(), |a| match &a.model {
            Some(m) => format!("{} ({m})", a.label),
            None => a.label.clone(),
        });
    format!("{orch} -> {exec}")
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

fn deserialize_opt_non_null<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorDetailKind {
    Task,
    Delivery,
    Files,
    Review,
}

impl MonitorDetailKind {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "task" => Some(Self::Task),
            "delivery" => Some(Self::Delivery),
            "files" => Some(Self::Files),
            "review" => Some(Self::Review),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Delivery => "delivery",
            Self::Files => "files",
            Self::Review => "review",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorDisplayKind {
    Task,
    Delivery,
    Review,
}

impl MonitorDisplayKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Delivery => "delivery",
            Self::Review => "review",
        }
    }

    pub fn expected_record_file(self) -> &'static str {
        match self {
            Self::Task => RUN_FILE,
            Self::Delivery => DELIVERY_FILE,
            Self::Review => RESOLUTION_FILE,
        }
    }
}

/// Cryptographic and semantic binding linking a non-authoritative display copy under
/// `.pairtern/monitor/<run_id>/display_<kind>.json` to its corresponding formal L0 record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MonitorDisplayBinding {
    pub record_file: String,
    pub record_sha256: Digest,
    pub task_id: TaskId,
    pub input_digest: Digest,
    #[serde(
        default,
        deserialize_with = "deserialize_opt_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub message_id: Option<MessageId>,
    #[serde(
        default,
        deserialize_with = "deserialize_opt_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub payload_digest: Option<Digest>,
    #[serde(
        default,
        deserialize_with = "deserialize_opt_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub delivery_outcome: Option<DeliveryOutcome>,
    #[serde(
        default,
        deserialize_with = "deserialize_opt_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub resolution_decision: Option<ResolutionDecision>,
}

/// Optional display-only full-text record explicitly prepared by a trusted local orchestrator
/// under `<store_root>/.pairtern/monitor/<run_id>/display_<kind>.json`.
///
/// Strictly read-only for the monitor; never authoritative, never replaces formal records,
/// and never bypasses claim/evidence boundaries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MonitorDisplayRecord {
    pub schema: String,
    pub run_id: RunId,
    pub kind: MonitorDisplayKind,
    pub authority: String,
    pub prepared_by: String,
    pub prepared_at: Timestamp,
    pub binding: MonitorDisplayBinding,
    pub text: String,
}

impl MonitorDisplayRecord {
    pub fn validate_common(
        &self,
        expected_run_id: &RunId,
        expected_kind: MonitorDisplayKind,
    ) -> Result<(), &'static str> {
        if self.schema != MONITOR_DISPLAY_SCHEMA {
            return Err("unsupported_display_schema");
        }
        if &self.run_id != expected_run_id || !is_safe_display_run_id(self.run_id.as_str()) {
            return Err("binding_mismatch");
        }
        if self.kind != expected_kind {
            return Err("binding_mismatch");
        }
        if self.authority != MONITOR_DISPLAY_AUTHORITY {
            return Err("invalid_authority");
        }
        if !is_valid_safe_label(&self.prepared_by, MAX_LABEL_BYTES) {
            return Err("invalid_prepared_by");
        }
        if self.binding.record_file != expected_kind.expected_record_file() {
            return Err("binding_mismatch");
        }
        if !is_valid_sha256_digest(&self.binding.record_sha256) {
            return Err("binding_mismatch");
        }
        if !is_valid_display_text(&self.text) {
            return Err("unsafe_content");
        }
        Ok(())
    }

    pub fn validate_task_binding(
        &self,
        run: &RunRecord,
        run_record_sha256: &Digest,
    ) -> Result<(), &'static str> {
        self.validate_common(&run.run_id, MonitorDisplayKind::Task)?;
        if &self.binding.record_sha256 != run_record_sha256
            || self.binding.task_id != run.task_id
            || self.binding.input_digest != run.input_digest
            || self.binding.message_id.is_some()
            || self.binding.payload_digest.is_some()
            || self.binding.delivery_outcome.is_some()
            || self.binding.resolution_decision.is_some()
        {
            return Err("binding_mismatch");
        }
        Ok(())
    }

    pub fn validate_delivery_binding(
        &self,
        run: &RunRecord,
        delivery: &DeliveryRecord,
        verified_artifact_digest: &Digest,
        delivery_record_sha256: &Digest,
    ) -> Result<(), &'static str> {
        self.validate_common(&run.run_id, MonitorDisplayKind::Delivery)?;
        if &self.binding.record_sha256 != delivery_record_sha256
            || self.binding.task_id != delivery.task_id
            || self.binding.input_digest != delivery.input_digest
            || self.binding.message_id.as_ref() != Some(&delivery.message_id)
            || self.binding.payload_digest.as_ref() != Some(&delivery.payload_digest)
            || self.binding.payload_digest.as_ref() != Some(verified_artifact_digest)
            || self.binding.delivery_outcome != Some(delivery.outcome)
            || self.binding.resolution_decision.is_some()
        {
            return Err("binding_mismatch");
        }
        Ok(())
    }

    pub fn validate_review_binding(
        &self,
        run: &RunRecord,
        delivery: &DeliveryRecord,
        resolution: &ResolutionRecord,
        resolution_record_sha256: &Digest,
    ) -> Result<(), &'static str> {
        self.validate_common(&run.run_id, MonitorDisplayKind::Review)?;
        if &self.binding.record_sha256 != resolution_record_sha256
            || self.binding.task_id != resolution.task_id
            || self.binding.input_digest != run.input_digest
            || self.binding.message_id.as_ref() != Some(&resolution.message_id)
            || self.binding.payload_digest.as_ref() != Some(&resolution.payload_digest)
            || self.binding.delivery_outcome != Some(delivery.outcome)
            || self.binding.delivery_outcome != Some(resolution.delivery_outcome)
            || self.binding.resolution_decision != Some(resolution.decision)
        {
            return Err("binding_mismatch");
        }
        Ok(())
    }
}

fn mask_business_task_prefix(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        let at_word_start = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if at_word_start
            && text[i..].starts_with("TASK-")
            && bytes.get(i + 5).is_some_and(u8::is_ascii_alphanumeric)
        {
            out.push_str("T_K-");
            i += 5;
            continue;
        }
        let ch = text[i..].chars().next().expect("valid utf8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Strictly validates non-authoritative plain-text display copy content.
///
/// Allows multi-line UTF-8 text with LF (`\n`) line breaks only, within strict byte and line
/// bounds. Rejects CR (`\r`), tabs, NUL, ANSI/C0/C1 control characters, Unicode bidi/line
/// separators, BOM/replacement characters, credentials/secret patterns, JWTs, UUIDs,
/// `CODEX_THREAD_ID`, and unsafe local/absolute/traversal path patterns.
pub fn is_valid_display_text(text: &str) -> bool {
    if text.trim().is_empty()
        || text.len() > MAX_MONITOR_DISPLAY_TEXT_BYTES
        || text.lines().count() > MAX_MONITOR_DISPLAY_LINES
    {
        return false;
    }
    for ch in text.chars() {
        if ch == '\n' {
            continue;
        }
        if is_control_or_bidi(ch) || matches!(ch, '\u{FEFF}' | '\u{FFFD}') {
            return false;
        }
    }
    if text.to_ascii_lowercase().contains("codex_thread_id") {
        return false;
    }
    if contains_uuid_pattern(text)
        || contains_embedded_jwt(text)
        || contains_unsafe_path_pattern(text)
    {
        return false;
    }
    let masked = mask_business_task_prefix(text);
    !contains_secret_pattern(&masked)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorDetailContentType {
    FullText,
    Summary,
    Unavailable,
}

impl MonitorDetailContentType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FullText => "full_text",
            Self::Summary => "summary",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorDetailSource {
    DisplayCopy,
    FormalAndMonitorMeta,
    FormalRecord,
    VerifiedArtifact,
    Unavailable,
}

impl MonitorDetailSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DisplayCopy => "display_copy",
            Self::FormalAndMonitorMeta => "formal_and_monitor_meta",
            Self::FormalRecord => "formal_record",
            Self::VerifiedArtifact => "verified_artifact",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayCopyState {
    Loaded,
    Absent,
    FallbackInvalid,
    BlockedStage,
    NotSupported,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MonitorDisplayCopyStatus {
    pub supported: bool,
    pub state: DisplayCopyState,
    pub non_authoritative: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepared_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepared_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding_record: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejection_code: Option<String>,
}

impl MonitorDisplayCopyStatus {
    fn not_supported() -> Self {
        Self {
            supported: false,
            state: DisplayCopyState::NotSupported,
            non_authoritative: true,
            prepared_by: None,
            prepared_at: None,
            binding_record: None,
            rejection_code: None,
        }
    }

    fn blocked_stage(code: &'static str) -> Self {
        Self {
            supported: true,
            state: DisplayCopyState::BlockedStage,
            non_authoritative: true,
            prepared_by: None,
            prepared_at: None,
            binding_record: None,
            rejection_code: Some(code.to_string()),
        }
    }

    fn absent() -> Self {
        Self {
            supported: true,
            state: DisplayCopyState::Absent,
            non_authoritative: true,
            prepared_by: None,
            prepared_at: None,
            binding_record: None,
            rejection_code: None,
        }
    }

    fn fallback_invalid(code: &'static str) -> Self {
        Self {
            supported: true,
            state: DisplayCopyState::FallbackInvalid,
            non_authoritative: true,
            prepared_by: None,
            prepared_at: None,
            binding_record: None,
            rejection_code: Some(code.to_string()),
        }
    }

    fn loaded(rec: &MonitorDisplayRecord) -> Self {
        Self {
            supported: true,
            state: DisplayCopyState::Loaded,
            non_authoritative: true,
            prepared_by: Some(rec.prepared_by.clone()),
            prepared_at: Some(rec.prepared_at.as_str().to_string()),
            binding_record: Some(rec.binding.record_file.clone()),
            rejection_code: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeKindCounts {
    pub added: usize,
    pub modified: usize,
    pub deleted: usize,
    pub other: usize,
}

impl ChangeKindCounts {
    fn record(&mut self, kind: &str) {
        match kind {
            "added" => self.added = self.added.saturating_add(1),
            "modified" => self.modified = self.modified.saturating_add(1),
            "deleted" => self.deleted = self.deleted.saturating_add(1),
            _ => self.other = self.other.saturating_add(1),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostCheckFact {
    pub name: String,
    pub exit_code: i32,
    pub passed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskDetailSummary {
    pub run_id: String,
    pub source: String,
    pub mode: String,
    pub formal_state: String,
    pub display_status: DisplayStatus,
    pub metadata_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestrator: Option<MonitorActor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor: Option<MonitorActor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_preview: Vec<String>,
    pub allowed_truncated: bool,
    pub sidecar_degraded: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryDetailSummary {
    pub formal_state: String,
    pub display_status: DisplayStatus,
    pub verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_file_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_kind_counts: Option<ChangeKindCounts>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_files_preview: Vec<String>,
    #[serde(default)]
    pub changed_files_truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_unknown_exit_code: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_mutation_after_last_command: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_checks: Vec<HostCheckFact>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_stage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_incomplete: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offending_paths_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notification: Option<NotificationSummary>,
    pub self_reported_tests_are_not_acceptance: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DetailFileEntry {
    pub path: String,
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilesDetailSummary {
    pub verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at: Option<String>,
    pub total_files: usize,
    pub shown_files: usize,
    pub truncated: bool,
    pub omitted_files: usize,
    pub max_files: usize,
    pub omitted_unsafe_files: usize,
    pub kind_counts: ChangeKindCounts,
    pub files: Vec<DetailFileEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewDetailSummary {
    pub formal_state: String,
    pub display_status: DisplayStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_outcome: Option<String>,
    pub reviewed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution_decision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acknowledged_at: Option<String>,
    pub next_actor: NextActor,
    pub verify_ack_only: bool,
    pub pending_action: String,
    pub merge_boundary_note: String,
    pub not_merged_by_default: bool,
    pub self_reported_tests_are_not_acceptance: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notification: Option<NotificationSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MonitorRunDetail {
    pub schema: String,
    pub run_id: String,
    pub kind: MonitorDetailKind,
    pub content_type: MonitorDetailContentType,
    pub content_source: MonitorDetailSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_timestamp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formal_timestamp: Option<String>,
    pub state_code: String,
    pub state_note: String,
    pub display_copy: MonitorDisplayCopyStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_summary: Option<TaskDetailSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_summary: Option<DeliveryDetailSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_summary: Option<FilesDetailSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_summary: Option<ReviewDetailSummary>,
}

struct ExtractedWorktreeFacts {
    artifact_kind: &'static str,
    total_files: usize,
    safe_files: Vec<DetailFileEntry>,
    omitted_unsafe_files: usize,
    kind_counts: ChangeKindCounts,
    host_checks: Vec<HostCheckFact>,
    command_count: Option<usize>,
    has_unknown_exit_code: Option<bool>,
    file_mutation_after_last_command: Option<bool>,
}

#[cfg(windows)]
fn extract_verified_worktree_facts(sub: &Submission) -> Option<ExtractedWorktreeFacts> {
    use crate::native::worktree::{ParsedWorktreeSummary, parse_worktree_summary};
    let proposal = sub.proposal.as_ref()?;
    match parse_worktree_summary(&proposal.text) {
        Ok(ParsedWorktreeSummary::V2(v2)) => {
            let mut safe_files = Vec::new();
            let mut omitted_unsafe_files = 0usize;
            let mut kind_counts = ChangeKindCounts::default();
            for c in &v2.changes {
                let safe_kind = sanitize_safe_code(&c.kind, MAX_LABEL_BYTES, "unknown");
                kind_counts.record(&safe_kind);
                if is_safe_relative_path(&c.path) {
                    safe_files.push(DetailFileEntry {
                        path: c.path.clone(),
                        kind: safe_kind,
                    });
                } else {
                    omitted_unsafe_files = omitted_unsafe_files.saturating_add(1);
                }
            }
            let host_checks = v2
                .checks
                .iter()
                .filter(|ck| ALLOWED_HOST_CHECK_NAMES.contains(&ck.name.as_str()))
                .map(|ck| HostCheckFact {
                    name: ck.name.clone(),
                    exit_code: ck.exit_code,
                    passed: ck.passed,
                })
                .collect();
            Some(ExtractedWorktreeFacts {
                artifact_kind: "worktree_v2",
                total_files: v2.changes.len(),
                safe_files,
                omitted_unsafe_files,
                kind_counts,
                host_checks,
                command_count: Some(v2.native_observation.total_command_steps),
                has_unknown_exit_code: Some(v2.native_observation.has_unknown_exit_code),
                file_mutation_after_last_command: Some(
                    v2.native_observation.file_mutation_after_last_command,
                ),
            })
        }
        Ok(ParsedWorktreeSummary::V1(v1)) => {
            let mut safe_files = Vec::new();
            let mut omitted_unsafe_files = 0usize;
            let mut kind_counts = ChangeKindCounts::default();
            for c in &v1.changes {
                let safe_kind = sanitize_safe_code(&c.kind, MAX_LABEL_BYTES, "unknown");
                kind_counts.record(&safe_kind);
                if is_safe_relative_path(&c.path) {
                    safe_files.push(DetailFileEntry {
                        path: c.path.clone(),
                        kind: safe_kind,
                    });
                } else {
                    omitted_unsafe_files = omitted_unsafe_files.saturating_add(1);
                }
            }
            let host_checks = v1
                .checks
                .iter()
                .filter(|ck| ALLOWED_HOST_CHECK_NAMES.contains(&ck.name.as_str()))
                .map(|ck| HostCheckFact {
                    name: ck.name.clone(),
                    exit_code: ck.exit_code,
                    passed: ck.passed,
                })
                .collect();
            Some(ExtractedWorktreeFacts {
                artifact_kind: "worktree_v1",
                total_files: v1.changes.len(),
                safe_files,
                omitted_unsafe_files,
                kind_counts,
                host_checks,
                command_count: None,
                has_unknown_exit_code: None,
                file_mutation_after_last_command: None,
            })
        }
        Err(_) => None,
    }
}

#[cfg(not(windows))]
fn extract_verified_worktree_facts(sub: &Submission) -> Option<ExtractedWorktreeFacts> {
    let proposal = sub.proposal.as_ref()?;
    let val = serde_json::from_str::<serde_json::Value>(&proposal.text).ok()?;
    let schema = val.get("schema").and_then(serde_json::Value::as_str)?;
    let artifact_kind = match schema {
        "pairtern.worktree.summary.v2" => "worktree_v2",
        "pairtern.worktree.summary.v1" => "worktree_v1",
        _ => return None,
    };
    let changes = val.get("changes").and_then(serde_json::Value::as_array)?;
    let mut safe_files = Vec::new();
    let mut omitted_unsafe_files = 0usize;
    let mut kind_counts = ChangeKindCounts::default();
    for c in changes {
        let raw_kind = c
            .get("kind")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown");
        let safe_kind = sanitize_safe_code(raw_kind, MAX_LABEL_BYTES, "unknown");
        kind_counts.record(&safe_kind);
        if let Some(p) = c.get("path").and_then(serde_json::Value::as_str)
            && is_safe_relative_path(p)
        {
            safe_files.push(DetailFileEntry {
                path: p.to_string(),
                kind: safe_kind,
            });
        } else {
            omitted_unsafe_files = omitted_unsafe_files.saturating_add(1);
        }
    }
    let mut host_checks = Vec::new();
    if let Some(checks) = val.get("checks").and_then(serde_json::Value::as_array) {
        for ck in checks {
            if let (Some(name), Some(exit_code), Some(passed)) = (
                ck.get("name").and_then(serde_json::Value::as_str),
                ck.get("exit_code")
                    .and_then(serde_json::Value::as_i64)
                    .and_then(|v| i32::try_from(v).ok()),
                ck.get("passed").and_then(serde_json::Value::as_bool),
            ) && ALLOWED_HOST_CHECK_NAMES.contains(&name)
            {
                host_checks.push(HostCheckFact {
                    name: name.to_string(),
                    exit_code,
                    passed,
                });
            }
        }
    }
    let (command_count, has_unknown_exit_code, file_mutation_after_last_command) =
        if artifact_kind == "worktree_v2" {
            let obs = val.get("native_observation");
            (
                obs.and_then(|o| o.get("total_command_steps"))
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok()),
                obs.and_then(|o| o.get("has_unknown_exit_code"))
                    .and_then(serde_json::Value::as_bool),
                obs.and_then(|o| o.get("file_mutation_after_last_command"))
                    .and_then(serde_json::Value::as_bool),
            )
        } else {
            (None, None, None)
        };
    Some(ExtractedWorktreeFacts {
        artifact_kind,
        total_files: changes.len(),
        safe_files,
        omitted_unsafe_files,
        kind_counts,
        host_checks,
        command_count,
        has_unknown_exit_code,
        file_mutation_after_last_command,
    })
}

/// Queries strictly read-only detail for a single run and detail kind (`task`, `delivery`,
/// `files`, or `review`).
///
/// Always binds to formal L0 records on disk, never writes any files, never reads raw prompts,
/// answers, review reasons/evidence, credentials, or arbitrary local paths, and falls back
/// cleanly to read-only summaries whenever optional display copies are absent, stage-blocked,
/// tampered, or invalid.
pub fn query_monitor_run_detail(
    base_path: &Path,
    run_id: &RunId,
    kind: MonitorDetailKind,
) -> Result<MonitorRunDetail, ProtocolError> {
    let now_secs = current_utc_unix_secs().unwrap_or(SYNTHETIC_FALLBACK_UNIX_SECS);
    query_monitor_run_detail_at(base_path, run_id, kind, now_secs)
}

pub fn query_monitor_run_detail_at(
    base_path: &Path,
    run_id: &RunId,
    kind: MonitorDetailKind,
    now_unix_secs: u64,
) -> Result<MonitorRunDetail, ProtocolError> {
    if !is_safe_display_run_id(run_id.as_str()) {
        return Err(ProtocolError::InvalidIdentifier {
            field: "run_id",
            reason: "run_id is not safe for monitor detail display".to_string(),
        });
    }
    if !verify_monitor_query_base_path(base_path)? {
        return Err(ProtocolError::RunNotFound {
            run_id: run_id.to_string(),
        });
    }

    let raw = inspect_run_by_id(base_path, run_id)?;
    let mut run_record = match &raw.run {
        RecordSlot::Present(r) => Some(r.clone()),
        _ => None,
    };
    let mut delivery_record = match &raw.delivery {
        RecordSlot::Present(d) => Some(d.clone()),
        _ => None,
    };
    let mut claim_record = match &raw.claim {
        RecordSlot::Present(c) => Some(c.clone()),
        _ => None,
    };
    let mut resolution_record = match &raw.resolution {
        RecordSlot::Present(r) => Some(r.clone()),
        _ => None,
    };
    let mut ack_record = match &raw.ack {
        RecordSlot::Present(a) => Some(a.clone()),
        _ => None,
    };
    let mut status = derive_run_status(raw);

    let sidecar = read_monitor_sidecar_readonly(base_path, run_id);
    let mut liveness = sidecar.liveness;
    if status.state == RunState::Created
        && liveness == LivenessState::StaleLock
        && let Ok(fresh_raw) = inspect_run_by_id(base_path, run_id)
    {
        let fresh_run = match &fresh_raw.run {
            RecordSlot::Present(r) => Some(r.clone()),
            _ => None,
        };
        let fresh_delivery = match &fresh_raw.delivery {
            RecordSlot::Present(d) => Some(d.clone()),
            _ => None,
        };
        let fresh_claim = match &fresh_raw.claim {
            RecordSlot::Present(c) => Some(c.clone()),
            _ => None,
        };
        let fresh_resolution = match &fresh_raw.resolution {
            RecordSlot::Present(r) => Some(r.clone()),
            _ => None,
        };
        let fresh_ack = match &fresh_raw.ack {
            RecordSlot::Present(a) => Some(a.clone()),
            _ => None,
        };
        let fresh_status = derive_run_status(fresh_raw);
        if fresh_status.state != RunState::Created {
            run_record = fresh_run;
            delivery_record = fresh_delivery;
            claim_record = fresh_claim;
            resolution_record = fresh_resolution;
            ack_record = fresh_ack;
            status = fresh_status;
        } else {
            liveness = probe_alive_lock(base_path, run_id);
        }
    }

    let created_at_unix = run_record
        .as_ref()
        .and_then(|r| parse_rfc3339_unix_secs(r.created_at.as_str()));
    let (display_status, next_actor, _, _) = derive_display_status(
        &status,
        liveness,
        sidecar.meta.as_ref(),
        sidecar.live.as_ref(),
        created_at_unix,
        now_unix_secs,
    );

    let is_simulation = status
        .task_id
        .as_ref()
        .is_some_and(|t| t.as_str() == SIMULATED_TASK_ID);
    let (run_source, run_mode) = if let Some(meta) = &sidecar.meta {
        ("monitored".to_string(), meta.mode.clone())
    } else if is_simulation {
        ("simulation".to_string(), "simulation".to_string())
    } else {
        ("formal_only".to_string(), "unknown".to_string())
    };

    let notification = match (run_record.as_ref(), delivery_record.as_ref()) {
        (Some(run_rec), Some(del_rec)) => {
            inspect_notification_summary(base_path, run_id, run_rec, del_rec)
        }
        _ => None,
    };

    match kind {
        MonitorDetailKind::Task => Ok(build_task_detail(
            base_path,
            run_id,
            &status,
            display_status,
            run_source,
            run_mode,
            run_record.as_ref(),
            &sidecar,
        )),
        MonitorDetailKind::Delivery => Ok(build_delivery_detail(
            base_path,
            run_id,
            &status,
            display_status,
            run_record.as_ref(),
            delivery_record.as_ref(),
            notification,
        )),
        MonitorDetailKind::Files => Ok(build_files_detail(
            base_path,
            run_id,
            &status,
            run_record.as_ref(),
            delivery_record.as_ref(),
        )),
        MonitorDetailKind::Review => Ok(build_review_detail(
            base_path,
            run_id,
            &status,
            display_status,
            next_actor,
            run_record.as_ref(),
            delivery_record.as_ref(),
            claim_record.as_ref(),
            resolution_record.as_ref(),
            ack_record.as_ref(),
            notification,
        )),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_task_detail(
    base_path: &Path,
    run_id: &RunId,
    status: &crate::query::RunStatus,
    display_status: DisplayStatus,
    run_source: String,
    run_mode: String,
    run_record: Option<&RunRecord>,
    sidecar: &LoadedMonitorSidecar,
) -> MonitorRunDetail {
    let formal_ts = run_record.map(|r| r.created_at.as_str().to_string());

    if status.state == RunState::Inconsistent || run_record.is_none() {
        return MonitorRunDetail {
            schema: MONITOR_DETAIL_SCHEMA.to_string(),
            run_id: run_id.to_string(),
            kind: MonitorDetailKind::Task,
            content_type: MonitorDetailContentType::Unavailable,
            content_source: MonitorDetailSource::Unavailable,
            content_timestamp: formal_ts.clone(),
            formal_timestamp: formal_ts,
            state_code: "inconsistent".to_string(),
            state_note: "Formal protocol records are inconsistent or corrupt; task detail is unavailable (inspect formal records manually)."
                .to_string(),
            display_copy: MonitorDisplayCopyStatus::blocked_stage("formal_inconsistent"),
            full_text: None,
            task_summary: None,
            delivery_summary: None,
            files_summary: None,
            review_summary: None,
        };
    }

    let run = run_record.expect("checked run_record is Some");
    let meta = sidecar.meta.as_ref();
    let (metadata_status, state_code, base_note) = if meta.is_some() {
        (
            "valid",
            "ready",
            "Read-only task summary from formal run record and verified monitor metadata.",
        )
    } else if sidecar.meta_corrupt {
        (
            "corrupt",
            "metadata_corrupt",
            "Monitor metadata (meta.json) is corrupt or rejected; showing formal run facts only.",
        )
    } else {
        (
            "missing",
            "metadata_missing",
            "No monitor metadata (meta.json) exists for this run; showing formal run facts only.",
        )
    };

    let allowed_count = meta.and_then(|m| m.allowed_count);
    let allowed_preview = meta.map(|m| m.allowed_preview.clone()).unwrap_or_default();
    let allowed_truncated = allowed_count.is_some_and(|c| c > allowed_preview.len());
    let started_at = meta.map(|m| m.started_at.as_str().to_string());
    let summary_source = if meta.is_some() {
        MonitorDetailSource::FormalAndMonitorMeta
    } else {
        MonitorDetailSource::FormalRecord
    };
    let summary_ts = started_at.clone().or_else(|| formal_ts.clone());

    let task_summary = TaskDetailSummary {
        run_id: run_id.to_string(),
        source: run_source,
        mode: run_mode,
        formal_state: status.state.as_str().to_string(),
        display_status,
        metadata_status: metadata_status.to_string(),
        task_code: meta.and_then(|m| m.task_code.clone()),
        task_title: meta.and_then(|m| m.task_title.clone()),
        orchestrator: meta.map(|m| m.orchestrator.clone()),
        executor: meta.map(|m| m.executor.clone()),
        workspace_label: meta.and_then(|m| m.workspace_label.clone()),
        started_at,
        created_at: formal_ts.clone(),
        timeout_secs: meta.and_then(|m| m.timeout_secs),
        allowed_count,
        allowed_preview,
        allowed_truncated,
        sidecar_degraded: sidecar.degraded,
    };

    let (content_type, content_source, content_timestamp, display_copy, full_text, state_note) =
        match read_monitor_display_readonly(base_path, run_id, MonitorDisplayKind::Task) {
            Ok(Some(display_rec)) => {
                match read_verified_formal_record_digest_readonly(base_path, run_id, RUN_FILE, run)
                {
                    Ok(Some(run_sha256)) => {
                        match display_rec.validate_task_binding(run, &run_sha256) {
                            Ok(()) => (
                                MonitorDetailContentType::FullText,
                                MonitorDetailSource::DisplayCopy,
                                Some(display_rec.prepared_at.as_str().to_string()),
                                MonitorDisplayCopyStatus::loaded(&display_rec),
                                Some(display_rec.text),
                                "Loaded non-authoritative task display copy bound to verified run.json (summary remains authoritative)."
                                    .to_string(),
                            ),
                            Err(code) => (
                                MonitorDetailContentType::Summary,
                                summary_source,
                                summary_ts,
                                MonitorDisplayCopyStatus::fallback_invalid(code),
                                None,
                                format!(
                                    "{base_note} Optional display copy was rejected ({code}); fell back to read-only summary."
                                ),
                            ),
                        }
                    }
                    Ok(None) | Err(_) => (
                        MonitorDetailContentType::Summary,
                        summary_source,
                        summary_ts,
                        MonitorDisplayCopyStatus::fallback_invalid("formal_record_unverifiable"),
                        None,
                        format!(
                            "{base_note} Optional display copy could not verify run.json digest; fell back to read-only summary."
                        ),
                    ),
                }
            }
            Ok(None) => (
                MonitorDetailContentType::Summary,
                summary_source,
                summary_ts,
                MonitorDisplayCopyStatus::absent(),
                None,
                base_note.to_string(),
            ),
            Err(code) => (
                MonitorDetailContentType::Summary,
                summary_source,
                summary_ts,
                MonitorDisplayCopyStatus::fallback_invalid(code),
                None,
                format!(
                    "{base_note} Optional display copy was rejected ({code}); fell back to read-only summary."
                ),
            ),
        };

    MonitorRunDetail {
        schema: MONITOR_DETAIL_SCHEMA.to_string(),
        run_id: run_id.to_string(),
        kind: MonitorDetailKind::Task,
        content_type,
        content_source,
        content_timestamp,
        formal_timestamp: formal_ts,
        state_code: state_code.to_string(),
        state_note,
        display_copy,
        full_text,
        task_summary: Some(task_summary),
        delivery_summary: None,
        files_summary: None,
        review_summary: None,
    }
}

fn build_delivery_detail(
    base_path: &Path,
    run_id: &RunId,
    status: &crate::query::RunStatus,
    display_status: DisplayStatus,
    run_record: Option<&RunRecord>,
    delivery_record: Option<&DeliveryRecord>,
    notification: Option<NotificationSummary>,
) -> MonitorRunDetail {
    let formal_ts = delivery_record
        .map(|d| d.delivered_at.as_str().to_string())
        .or_else(|| run_record.map(|r| r.created_at.as_str().to_string()));

    if status.state == RunState::Inconsistent {
        return MonitorRunDetail {
            schema: MONITOR_DETAIL_SCHEMA.to_string(),
            run_id: run_id.to_string(),
            kind: MonitorDetailKind::Delivery,
            content_type: MonitorDetailContentType::Unavailable,
            content_source: MonitorDetailSource::Unavailable,
            content_timestamp: formal_ts.clone(),
            formal_timestamp: formal_ts,
            state_code: "inconsistent".to_string(),
            state_note: "Formal protocol records are inconsistent or corrupt; delivery detail is unavailable."
                .to_string(),
            display_copy: MonitorDisplayCopyStatus::blocked_stage("formal_inconsistent"),
            full_text: None,
            task_summary: None,
            delivery_summary: None,
            files_summary: None,
            review_summary: None,
        };
    }

    if status.state == RunState::Created {
        return MonitorRunDetail {
            schema: MONITOR_DETAIL_SCHEMA.to_string(),
            run_id: run_id.to_string(),
            kind: MonitorDetailKind::Delivery,
            content_type: MonitorDetailContentType::Unavailable,
            content_source: MonitorDetailSource::Unavailable,
            content_timestamp: formal_ts.clone(),
            formal_timestamp: formal_ts,
            state_code: "not_delivered".to_string(),
            state_note: "Run has not recorded a formal delivery yet; delivery detail is unavailable until formal delivery completes."
                .to_string(),
            display_copy: MonitorDisplayCopyStatus::blocked_stage("stage_not_reached"),
            full_text: None,
            task_summary: None,
            delivery_summary: None,
            files_summary: None,
            review_summary: None,
        };
    }

    let (Some(run), Some(delivery)) = (run_record, delivery_record) else {
        return MonitorRunDetail {
            schema: MONITOR_DETAIL_SCHEMA.to_string(),
            run_id: run_id.to_string(),
            kind: MonitorDetailKind::Delivery,
            content_type: MonitorDetailContentType::Unavailable,
            content_source: MonitorDetailSource::Unavailable,
            content_timestamp: formal_ts.clone(),
            formal_timestamp: formal_ts,
            state_code: "inconsistent".to_string(),
            state_note: "Formal run or delivery record is missing; delivery detail is unavailable."
                .to_string(),
            display_copy: MonitorDisplayCopyStatus::blocked_stage("formal_inconsistent"),
            full_text: None,
            task_summary: None,
            delivery_summary: None,
            files_summary: None,
            review_summary: None,
        };
    };

    let delivered_at = delivery.delivered_at.as_str().to_string();
    let (artifact, verified_artifact_digest) = match load_strict_verified_artifact(
        base_path, run, delivery,
    ) {
        Ok(pair) => pair,
        Err(HandoffError::Simulation(SimulationError::ArtifactMissing { .. })) => {
            return MonitorRunDetail {
                    schema: MONITOR_DETAIL_SCHEMA.to_string(),
                    run_id: run_id.to_string(),
                    kind: MonitorDetailKind::Delivery,
                    content_type: MonitorDetailContentType::Unavailable,
                    content_source: MonitorDetailSource::Unavailable,
                    content_timestamp: Some(delivered_at.clone()),
                    formal_timestamp: Some(delivered_at.clone()),
                    state_code: "artifact_missing".to_string(),
                    state_note: "Delivery record exists, but the bound artifact file is missing; untrusted content is withheld."
                        .to_string(),
                    display_copy: MonitorDisplayCopyStatus::blocked_stage("artifact_unverified"),
                    full_text: None,
                    task_summary: None,
                    delivery_summary: Some(DeliveryDetailSummary {
                        formal_state: status.state.as_str().to_string(),
                        display_status,
                        verified: false,
                        delivery_outcome: Some(delivery.outcome.as_str().to_string()),
                        delivered_at: Some(delivered_at),
                        artifact_kind: None,
                        changed_file_count: None,
                        change_kind_counts: None,
                        changed_files_preview: Vec::new(),
                        changed_files_truncated: false,
                        command_count: None,
                        has_unknown_exit_code: None,
                        file_mutation_after_last_command: None,
                        host_checks: Vec::new(),
                        failure_stage: None,
                        failure_code: None,
                        failure_incomplete: None,
                        offending_paths_count: None,
                        notification,
                        self_reported_tests_are_not_acceptance: true,
                    }),
                    files_summary: None,
                    review_summary: None,
                };
        }
        Err(_) => {
            return MonitorRunDetail {
                    schema: MONITOR_DETAIL_SCHEMA.to_string(),
                    run_id: run_id.to_string(),
                    kind: MonitorDetailKind::Delivery,
                    content_type: MonitorDetailContentType::Unavailable,
                    content_source: MonitorDetailSource::Unavailable,
                    content_timestamp: Some(delivered_at.clone()),
                    formal_timestamp: Some(delivered_at.clone()),
                    state_code: "artifact_corrupt".to_string(),
                    state_note: "Delivery artifact failed strict integrity or binding verification; untrusted content is withheld."
                        .to_string(),
                    display_copy: MonitorDisplayCopyStatus::blocked_stage("artifact_unverified"),
                    full_text: None,
                    task_summary: None,
                    delivery_summary: Some(DeliveryDetailSummary {
                        formal_state: status.state.as_str().to_string(),
                        display_status,
                        verified: false,
                        delivery_outcome: Some(delivery.outcome.as_str().to_string()),
                        delivered_at: Some(delivered_at),
                        artifact_kind: None,
                        changed_file_count: None,
                        change_kind_counts: None,
                        changed_files_preview: Vec::new(),
                        changed_files_truncated: false,
                        command_count: None,
                        has_unknown_exit_code: None,
                        file_mutation_after_last_command: None,
                        host_checks: Vec::new(),
                        failure_stage: None,
                        failure_code: None,
                        failure_incomplete: None,
                        offending_paths_count: None,
                        notification,
                        self_reported_tests_are_not_acceptance: true,
                    }),
                    files_summary: None,
                    review_summary: None,
                };
        }
    };

    let mut summary = DeliveryDetailSummary {
        formal_state: status.state.as_str().to_string(),
        display_status,
        verified: true,
        delivery_outcome: Some(delivery.outcome.as_str().to_string()),
        delivered_at: Some(delivered_at.clone()),
        artifact_kind: None,
        changed_file_count: None,
        change_kind_counts: None,
        changed_files_preview: Vec::new(),
        changed_files_truncated: false,
        command_count: None,
        has_unknown_exit_code: None,
        file_mutation_after_last_command: None,
        host_checks: Vec::new(),
        failure_stage: None,
        failure_code: None,
        failure_incomplete: None,
        offending_paths_count: None,
        notification,
        self_reported_tests_are_not_acceptance: true,
    };

    let (state_code, base_note) = match (delivery.outcome, artifact.payload) {
        (DeliveryOutcome::Success, ArtifactPayload::Development(sub)) => {
            if let Some(wt) = extract_verified_worktree_facts(&sub) {
                summary.artifact_kind = Some(wt.artifact_kind.to_string());
                summary.changed_file_count = Some(wt.total_files);
                summary.change_kind_counts = Some(wt.kind_counts);
                summary.changed_files_truncated = wt.total_files > MAX_CHANGED_FILES_PREVIEW;
                summary.changed_files_preview = wt
                    .safe_files
                    .into_iter()
                    .take(MAX_CHANGED_FILES_PREVIEW)
                    .map(|f| f.path)
                    .collect();
                summary.command_count = wt.command_count;
                summary.has_unknown_exit_code = wt.has_unknown_exit_code;
                summary.file_mutation_after_last_command = wt.file_mutation_after_last_command;
                summary.host_checks = wt.host_checks;
            } else {
                summary.artifact_kind = Some("development_proposal".to_string());
            }
            (
                "delivery_succeeded",
                "Strictly verified delivery summary (observed commands and self-reported tests are NOT acceptance; independent origin-session review is required).",
            )
        }
        (DeliveryOutcome::Success, ArtifactPayload::SuccessCandidate(_)) => {
            summary.artifact_kind = Some("simulation".to_string());
            (
                "delivery_succeeded",
                "Strictly verified simulation delivery summary (not an accepted production delivery).",
            )
        }
        (DeliveryOutcome::Failure, ArtifactPayload::Development(sub)) => {
            summary.artifact_kind = Some("development_failure".to_string());
            if let Some(details) = sub.failure_details {
                if is_valid_safe_code(&details.stage, MAX_LABEL_BYTES) {
                    summary.failure_stage = Some(details.stage);
                }
                if let Some(code) = details.detail_code
                    && is_valid_safe_code(&code, MAX_LABEL_BYTES)
                {
                    summary.failure_code = Some(code);
                }
                summary.failure_incomplete = Some(details.incomplete);
                summary.offending_paths_count = Some(details.offending_paths.len());
            }
            if summary.failure_code.is_none()
                && let Some(code) = sub.failure
                && is_valid_safe_code(&code, MAX_LABEL_BYTES)
            {
                summary.failure_code = Some(code);
            }
            (
                "delivery_failed",
                "Strictly verified failure delivery summary (no accepted deliverable; awaits or completed origin-session failure explanation).",
            )
        }
        (DeliveryOutcome::Failure, ArtifactPayload::ExecutionFailure(fail)) => {
            summary.artifact_kind = Some("execution_failure".to_string());
            if is_valid_safe_code(&fail.stage, MAX_LABEL_BYTES) {
                summary.failure_stage = Some(fail.stage);
            }
            let norm_code = fail.error_code.to_ascii_lowercase();
            if is_valid_safe_code(&norm_code, MAX_LABEL_BYTES) {
                summary.failure_code = Some(norm_code);
            }
            (
                "delivery_failed",
                "Strictly verified execution failure delivery summary (no accepted deliverable).",
            )
        }
        (DeliveryOutcome::Success, _) => (
            "delivery_succeeded",
            "Strictly verified delivery summary (observed commands and self-reported tests are NOT acceptance).",
        ),
        (DeliveryOutcome::Failure, _) => (
            "delivery_failed",
            "Strictly verified failure delivery summary (no accepted deliverable).",
        ),
    };

    let (content_type, content_source, content_timestamp, display_copy, full_text, state_note) =
        match read_monitor_display_readonly(base_path, run_id, MonitorDisplayKind::Delivery) {
            Ok(Some(display_rec)) => match read_verified_formal_record_digest_readonly(
                base_path,
                run_id,
                DELIVERY_FILE,
                delivery,
            ) {
                Ok(Some(del_sha256)) => match display_rec.validate_delivery_binding(
                    run,
                    delivery,
                    &verified_artifact_digest,
                    &del_sha256,
                ) {
                    Ok(()) => (
                        MonitorDetailContentType::FullText,
                        MonitorDetailSource::DisplayCopy,
                        Some(display_rec.prepared_at.as_str().to_string()),
                        MonitorDisplayCopyStatus::loaded(&display_rec),
                        Some(display_rec.text),
                        "Loaded non-authoritative delivery display copy bound to verified delivery.json and artifact digest (self-reported tests are NOT acceptance)."
                            .to_string(),
                    ),
                    Err(code) => (
                        MonitorDetailContentType::Summary,
                        MonitorDetailSource::VerifiedArtifact,
                        Some(delivered_at.clone()),
                        MonitorDisplayCopyStatus::fallback_invalid(code),
                        None,
                        format!(
                            "{base_note} Optional display copy was rejected ({code}); fell back to read-only summary."
                        ),
                    ),
                },
                Ok(None) | Err(_) => (
                    MonitorDetailContentType::Summary,
                    MonitorDetailSource::VerifiedArtifact,
                    Some(delivered_at.clone()),
                    MonitorDisplayCopyStatus::fallback_invalid("formal_record_unverifiable"),
                    None,
                    format!(
                        "{base_note} Optional display copy could not verify delivery.json digest; fell back to read-only summary."
                    ),
                ),
            },
            Ok(None) => (
                MonitorDetailContentType::Summary,
                MonitorDetailSource::VerifiedArtifact,
                Some(delivered_at.clone()),
                MonitorDisplayCopyStatus::absent(),
                None,
                base_note.to_string(),
            ),
            Err(code) => (
                MonitorDetailContentType::Summary,
                MonitorDetailSource::VerifiedArtifact,
                Some(delivered_at.clone()),
                MonitorDisplayCopyStatus::fallback_invalid(code),
                None,
                format!(
                    "{base_note} Optional display copy was rejected ({code}); fell back to read-only summary."
                ),
            ),
        };

    MonitorRunDetail {
        schema: MONITOR_DETAIL_SCHEMA.to_string(),
        run_id: run_id.to_string(),
        kind: MonitorDetailKind::Delivery,
        content_type,
        content_source,
        content_timestamp,
        formal_timestamp: Some(delivered_at),
        state_code: state_code.to_string(),
        state_note,
        display_copy,
        full_text,
        task_summary: None,
        delivery_summary: Some(summary),
        files_summary: None,
        review_summary: None,
    }
}

fn build_files_detail(
    base_path: &Path,
    run_id: &RunId,
    status: &crate::query::RunStatus,
    run_record: Option<&RunRecord>,
    delivery_record: Option<&DeliveryRecord>,
) -> MonitorRunDetail {
    let formal_ts = delivery_record
        .map(|d| d.delivered_at.as_str().to_string())
        .or_else(|| run_record.map(|r| r.created_at.as_str().to_string()));

    let unavailable = |state_code: &str, state_note: &str, ts: Option<String>| MonitorRunDetail {
        schema: MONITOR_DETAIL_SCHEMA.to_string(),
        run_id: run_id.to_string(),
        kind: MonitorDetailKind::Files,
        content_type: MonitorDetailContentType::Unavailable,
        content_source: MonitorDetailSource::Unavailable,
        content_timestamp: ts.clone(),
        formal_timestamp: ts,
        state_code: state_code.to_string(),
        state_note: state_note.to_string(),
        display_copy: MonitorDisplayCopyStatus::not_supported(),
        full_text: None,
        task_summary: None,
        delivery_summary: None,
        files_summary: None,
        review_summary: None,
    };

    if status.state == RunState::Inconsistent {
        return unavailable(
            "inconsistent",
            "Formal protocol records are inconsistent or corrupt; changed-file manifest is unavailable.",
            formal_ts,
        );
    }

    if status.state == RunState::Created {
        return unavailable(
            "not_delivered",
            "Run has not recorded a formal delivery yet; no verified changed-file manifest is available.",
            formal_ts,
        );
    }

    let (Some(run), Some(delivery)) = (run_record, delivery_record) else {
        return unavailable(
            "inconsistent",
            "Formal run or delivery record is missing; changed-file manifest is unavailable.",
            formal_ts,
        );
    };

    let delivered_at = delivery.delivered_at.as_str().to_string();
    if delivery.outcome == DeliveryOutcome::Failure {
        return unavailable(
            "delivery_failed",
            "Delivery failed; no verified changed-file manifest is available.",
            Some(delivered_at),
        );
    }

    let (artifact, _digest) = match load_strict_verified_artifact(base_path, run, delivery) {
        Ok(pair) => pair,
        Err(HandoffError::Simulation(SimulationError::ArtifactMissing { .. })) => {
            return unavailable(
                "artifact_missing",
                "Delivery artifact file is missing; cannot load verified changed-file manifest.",
                Some(delivered_at),
            );
        }
        Err(_) => {
            return unavailable(
                "artifact_corrupt",
                "Delivery artifact failed strict integrity or binding verification; changed-file manifest is withheld.",
                Some(delivered_at),
            );
        }
    };

    let ArtifactPayload::Development(sub) = artifact.payload else {
        return unavailable(
            "not_applicable",
            "This delivery mode does not carry a worktree changed-file manifest.",
            Some(delivered_at),
        );
    };

    let Some(wt) = extract_verified_worktree_facts(&sub) else {
        return unavailable(
            "not_applicable",
            "Verified delivery does not contain a structured worktree file summary.",
            Some(delivered_at),
        );
    };

    let files: Vec<DetailFileEntry> = wt.safe_files.into_iter().take(MAX_DETAIL_FILES).collect();
    let shown_files = files.len();
    let omitted_files = wt.total_files.saturating_sub(shown_files);
    let truncated = omitted_files > 0;
    let state_note = if truncated {
        format!(
            "Verified changed-file manifest from delivery artifact ({shown_files} of {} shown; {omitted_files} omitted by display cap).",
            wt.total_files
        )
    } else {
        format!(
            "Verified changed-file manifest from delivery artifact ({shown_files} of {} files).",
            wt.total_files
        )
    };

    MonitorRunDetail {
        schema: MONITOR_DETAIL_SCHEMA.to_string(),
        run_id: run_id.to_string(),
        kind: MonitorDetailKind::Files,
        content_type: MonitorDetailContentType::Summary,
        content_source: MonitorDetailSource::VerifiedArtifact,
        content_timestamp: Some(delivered_at.clone()),
        formal_timestamp: Some(delivered_at.clone()),
        state_code: "ready".to_string(),
        state_note,
        display_copy: MonitorDisplayCopyStatus::not_supported(),
        full_text: None,
        task_summary: None,
        delivery_summary: None,
        files_summary: Some(FilesDetailSummary {
            verified: true,
            delivered_at: Some(delivered_at),
            total_files: wt.total_files,
            shown_files,
            truncated,
            omitted_files,
            max_files: MAX_DETAIL_FILES,
            omitted_unsafe_files: wt.omitted_unsafe_files,
            kind_counts: wt.kind_counts,
            files,
        }),
        review_summary: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_review_detail(
    base_path: &Path,
    run_id: &RunId,
    status: &crate::query::RunStatus,
    display_status: DisplayStatus,
    next_actor: NextActor,
    run_record: Option<&RunRecord>,
    delivery_record: Option<&DeliveryRecord>,
    claim_record: Option<&ClaimRecord>,
    resolution_record: Option<&ResolutionRecord>,
    ack_record: Option<&AckRecord>,
    notification: Option<NotificationSummary>,
) -> MonitorRunDetail {
    let formal_ts = ack_record
        .map(|a| a.acknowledged_at.as_str().to_string())
        .or_else(|| resolution_record.map(|r| r.resolved_at.as_str().to_string()))
        .or_else(|| claim_record.map(|c| c.claimed_at.as_str().to_string()))
        .or_else(|| delivery_record.map(|d| d.delivered_at.as_str().to_string()))
        .or_else(|| run_record.map(|r| r.created_at.as_str().to_string()));

    if status.state == RunState::Inconsistent {
        return MonitorRunDetail {
            schema: MONITOR_DETAIL_SCHEMA.to_string(),
            run_id: run_id.to_string(),
            kind: MonitorDetailKind::Review,
            content_type: MonitorDetailContentType::Unavailable,
            content_source: MonitorDetailSource::Unavailable,
            content_timestamp: formal_ts.clone(),
            formal_timestamp: formal_ts,
            state_code: "inconsistent".to_string(),
            state_note: "Formal protocol records are inconsistent or corrupt; review detail is unavailable (inspect formal records manually)."
                .to_string(),
            display_copy: MonitorDisplayCopyStatus::blocked_stage("formal_inconsistent"),
            full_text: None,
            task_summary: None,
            delivery_summary: None,
            files_summary: None,
            review_summary: None,
        };
    }

    if status.state == RunState::Created {
        return MonitorRunDetail {
            schema: MONITOR_DETAIL_SCHEMA.to_string(),
            run_id: run_id.to_string(),
            kind: MonitorDetailKind::Review,
            content_type: MonitorDetailContentType::Unavailable,
            content_source: MonitorDetailSource::Unavailable,
            content_timestamp: formal_ts.clone(),
            formal_timestamp: formal_ts,
            state_code: "not_delivered".to_string(),
            state_note: "Run has not been delivered yet; review stage has not started.".to_string(),
            display_copy: MonitorDisplayCopyStatus::blocked_stage("stage_not_reached"),
            full_text: None,
            task_summary: None,
            delivery_summary: None,
            files_summary: None,
            review_summary: None,
        };
    }

    let (state_code, reviewed, pending_action, merge_boundary_note, base_note) = match status.state
    {
        RunState::AwaitingReview => (
            "not_reviewed",
            false,
            "Origin session must claim and independently review the delivery before any acceptance decision.",
            "Unreviewed and unmerged: no formal decision exists yet; worker self-reported tests and notifications are not acceptance.",
            "Delivery recorded; independent origin-session review has not started yet.",
        ),
        RunState::AwaitingExplanation => (
            "awaiting_explanation",
            false,
            "Origin session must claim and explain the delivery failure.",
            "Failure delivery (unmerged, no accepted deliverable): awaits origin-session failure explanation.",
            "Failure delivery recorded; origin-session failure explanation has not started yet.",
        ),
        RunState::ReviewClaimed => (
            "review_in_progress",
            false,
            "Claimed by origin session; complete independent review and persist formal resolution.",
            "Review in progress and unmerged: no formal decision is persisted yet.",
            "Origin session has claimed this delivery for independent review; no formal decision yet.",
        ),
        RunState::ExplanationClaimed => (
            "explanation_in_progress",
            false,
            "Claimed by origin session; persist formal failure_explained resolution.",
            "Failure explanation in progress (unmerged, no accepted deliverable).",
            "Origin session has claimed this failed delivery for explanation; no formal decision yet.",
        ),
        RunState::AckPending => {
            let boundary = match status.resolution_decision {
                Some(ResolutionDecision::Accepted) => {
                    "Accepted decision persisted (ACK pending): does NOT imply code is merged, integrated, or committed."
                }
                Some(ResolutionDecision::Rejected) => {
                    "Rejected decision persisted (ACK pending): delivery is NOT accepted and NOT merged."
                }
                Some(ResolutionDecision::FailureExplained) => {
                    "Failure explained persisted (ACK pending): no accepted or merged delivery."
                }
                None => "Resolution persisted; unmerged by default.",
            };
            (
                "ack_pending",
                true,
                "Verify and record ACK only (do NOT re-review or alter the persisted decision).",
                boundary,
                "Formal resolution is persisted and awaiting ACK only (raw review reason/evidence are never exposed by monitor).",
            )
        }
        RunState::Completed => {
            let boundary = match status.resolution_decision {
                Some(ResolutionDecision::Accepted) => {
                    "Completed (accepted + acknowledged): handled does NOT imply merged, integrated, or committed into main branch."
                }
                Some(ResolutionDecision::Rejected) => {
                    "Completed (rejected + acknowledged): delivery was NOT accepted and NOT merged."
                }
                Some(ResolutionDecision::FailureExplained) => {
                    "Completed (failure_explained + acknowledged): no accepted or merged delivery."
                }
                None => "Completed; unmerged by default.",
            };
            (
                "completed",
                true,
                "No pending protocol action (run completed; integration/merge remains an explicit separate step).",
                boundary,
                "Formal resolution and ACK are recorded (raw review reason/evidence are never exposed by monitor).",
            )
        }
        RunState::Created | RunState::Inconsistent => unreachable!("handled above"),
    };

    let review_summary = ReviewDetailSummary {
        formal_state: status.state.as_str().to_string(),
        display_status,
        delivery_outcome: status.delivery_outcome.map(|o| o.as_str().to_string()),
        reviewed,
        resolution_decision: status.resolution_decision.map(|d| d.as_str().to_string()),
        claimed_at: claim_record.map(|c| c.claimed_at.as_str().to_string()),
        resolved_at: resolution_record.map(|r| r.resolved_at.as_str().to_string()),
        acknowledged_at: ack_record.map(|a| a.acknowledged_at.as_str().to_string()),
        next_actor,
        verify_ack_only: status.verify_ack_only,
        pending_action: pending_action.to_string(),
        merge_boundary_note: merge_boundary_note.to_string(),
        not_merged_by_default: true,
        self_reported_tests_are_not_acceptance: true,
        notification,
    };

    // Stage isolation: NEVER open or display `display_review.json` until formal `resolution.json`
    // is persisted and validated (`AckPending` or `Completed`).
    if !reviewed {
        return MonitorRunDetail {
            schema: MONITOR_DETAIL_SCHEMA.to_string(),
            run_id: run_id.to_string(),
            kind: MonitorDetailKind::Review,
            content_type: MonitorDetailContentType::Summary,
            content_source: MonitorDetailSource::FormalRecord,
            content_timestamp: formal_ts.clone(),
            formal_timestamp: formal_ts,
            state_code: state_code.to_string(),
            state_note: base_note.to_string(),
            display_copy: MonitorDisplayCopyStatus::blocked_stage("stage_not_reached"),
            full_text: None,
            task_summary: None,
            delivery_summary: None,
            files_summary: None,
            review_summary: Some(review_summary),
        };
    }

    let (Some(run), Some(delivery), Some(resolution)) =
        (run_record, delivery_record, resolution_record)
    else {
        return MonitorRunDetail {
            schema: MONITOR_DETAIL_SCHEMA.to_string(),
            run_id: run_id.to_string(),
            kind: MonitorDetailKind::Review,
            content_type: MonitorDetailContentType::Unavailable,
            content_source: MonitorDetailSource::Unavailable,
            content_timestamp: formal_ts.clone(),
            formal_timestamp: formal_ts,
            state_code: "inconsistent".to_string(),
            state_note: "Formal resolution records are missing; review detail is unavailable."
                .to_string(),
            display_copy: MonitorDisplayCopyStatus::blocked_stage("formal_inconsistent"),
            full_text: None,
            task_summary: None,
            delivery_summary: None,
            files_summary: None,
            review_summary: None,
        };
    };

    let (content_type, content_source, content_timestamp, display_copy, full_text, state_note) =
        match read_monitor_display_readonly(base_path, run_id, MonitorDisplayKind::Review) {
            Ok(Some(display_rec)) => match read_verified_formal_record_digest_readonly(
                base_path,
                run_id,
                RESOLUTION_FILE,
                resolution,
            ) {
                Ok(Some(res_sha256)) => {
                    match display_rec.validate_review_binding(run, delivery, resolution, &res_sha256)
                    {
                        Ok(()) => (
                            MonitorDetailContentType::FullText,
                            MonitorDetailSource::DisplayCopy,
                            Some(display_rec.prepared_at.as_str().to_string()),
                            MonitorDisplayCopyStatus::loaded(&display_rec),
                            Some(display_rec.text),
                            "Loaded non-authoritative review display copy bound to verified resolution.json (formal decision and unmerged boundary remain authoritative)."
                                .to_string(),
                        ),
                        Err(code) => (
                            MonitorDetailContentType::Summary,
                            MonitorDetailSource::FormalRecord,
                            formal_ts.clone(),
                            MonitorDisplayCopyStatus::fallback_invalid(code),
                            None,
                            format!(
                                "{base_note} Optional display copy was rejected ({code}); fell back to read-only summary."
                            ),
                        ),
                    }
                }
                Ok(None) | Err(_) => (
                    MonitorDetailContentType::Summary,
                    MonitorDetailSource::FormalRecord,
                    formal_ts.clone(),
                    MonitorDisplayCopyStatus::fallback_invalid("formal_record_unverifiable"),
                    None,
                    format!(
                        "{base_note} Optional display copy could not verify resolution.json digest; fell back to read-only summary."
                    ),
                ),
            },
            Ok(None) => (
                MonitorDetailContentType::Summary,
                MonitorDetailSource::FormalRecord,
                formal_ts.clone(),
                MonitorDisplayCopyStatus::absent(),
                None,
                base_note.to_string(),
            ),
            Err(code) => (
                MonitorDetailContentType::Summary,
                MonitorDetailSource::FormalRecord,
                formal_ts.clone(),
                MonitorDisplayCopyStatus::fallback_invalid(code),
                None,
                format!(
                    "{base_note} Optional display copy was rejected ({code}); fell back to read-only summary."
                ),
            ),
        };

    MonitorRunDetail {
        schema: MONITOR_DETAIL_SCHEMA.to_string(),
        run_id: run_id.to_string(),
        kind: MonitorDetailKind::Review,
        content_type,
        content_source,
        content_timestamp,
        formal_timestamp: formal_ts,
        state_code: state_code.to_string(),
        state_note,
        display_copy,
        full_text,
        task_summary: None,
        delivery_summary: None,
        files_summary: None,
        review_summary: Some(review_summary),
    }
}
