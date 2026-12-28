use std::collections::BTreeSet;
use std::fmt::{self, Write as _};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::{
    self, DeserializeOwned, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::host::{
    EVENT_ID_PREFIX, EventId, HostContext, HostDispatchResult, NotificationEvent, SafeReasonCode,
    SessionUuid,
};
use crate::protocol::{
    DeliveryOutcome, DeliveryRecord, Digest, MessageId, NonEmptyText, ProtocolError, RunId,
    RunRecord, TaskId, ThreadId, Timestamp,
};
use crate::simulation::{
    SIMULATED_ORIGIN_THREAD_ID, compute_sha256_digest, is_valid_sha256_digest,
};
use crate::storage::STORE_DIR_NAME;
use crate::workflow::is_reparse_or_symlink;

pub const NOTIFICATIONS_DIR_NAME: &str = "notifications";
pub const INTENT_FILE: &str = "intent.json";
pub const RECEIPT_FILE: &str = "receipt.json";
pub(crate) const RECEIPT_CONFLICT_FILE: &str = "receipt_conflict.json";
pub const NOTIFICATION_SCHEMA_VERSION: u32 = 1;
pub const MAX_NOTIFICATION_BYTES: u64 = 64 * 1024;

const NOTIFY_TEMP_PREFIX: &str = ".pairtern-notify-tmp-";
const CANONICAL_NOTIFICATION_FILES: [&str; 3] = [INTENT_FILE, RECEIPT_FILE, RECEIPT_CONFLICT_FILE];

static NOTIFY_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationError {
    UnsupportedVersion {
        file: String,
        expected: u32,
        found: u32,
    },
    UnsafePath {
        path: String,
        reason: String,
    },
    CorruptRecord {
        file: String,
        reason: String,
    },
    BindingMismatch {
        file: String,
        field: &'static str,
        expected: String,
        actual: String,
    },
    Io {
        operation: &'static str,
        message: String,
    },
}

impl fmt::Display for NotificationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedVersion {
                file,
                expected,
                found,
            } => write!(
                f,
                "unsupported notification schema version {found} in '{file}' (expected {expected})"
            ),
            Self::UnsafePath { path, reason } => {
                write!(f, "unsafe notification path '{path}': {reason}")
            }
            Self::CorruptRecord { file, reason } => {
                write!(f, "corrupt notification record '{file}': {reason}")
            }
            Self::BindingMismatch {
                file,
                field,
                expected,
                actual,
            } => write!(
                f,
                "notification binding mismatch in '{file}' for '{field}': expected '{expected}', got '{actual}'"
            ),
            Self::Io { operation, message } => {
                write!(f, "notification I/O error during {operation}: {message}")
            }
        }
    }
}

impl std::error::Error for NotificationError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationReceiptStatus {
    Accepted,
    Rejected,
    Uncertain,
}

impl NotificationReceiptStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
            Self::Uncertain => "uncertain",
        }
    }

    /// Returns `true` only when the host explicitly accepted the notification.
    /// `Rejected` and `Uncertain` (timeout/unknown) are never treated as success.
    pub fn is_accepted(self) -> bool {
        matches!(self, Self::Accepted)
    }
}

impl fmt::Display for NotificationReceiptStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UncertainReason {
    Timeout,
    Unknown,
}

impl UncertainReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for UncertainReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Persisted before notifying the bound origin at `.pairtern/notifications/<run_id>/intent.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotificationIntentRecord {
    pub version: u32,
    pub event_id: EventId,
    pub run_id: RunId,
    pub task_id: TaskId,
    pub origin_thread_id: ThreadId,
    pub origin_session_uuid: SessionUuid,
    pub input_digest: Digest,
    pub message_id: MessageId,
    pub delivery_outcome: DeliveryOutcome,
    pub payload_digest: Digest,
    pub created_at: Timestamp,
    pub message: NonEmptyText,
}

impl NotificationIntentRecord {
    pub fn new(
        run: &RunRecord,
        delivery: &DeliveryRecord,
        host_ctx: &HostContext,
        created_at: Timestamp,
    ) -> Result<Self, NotificationError> {
        let event_id = compute_event_id(run, delivery, host_ctx.session_uuid());
        let message = build_safe_notification_message(
            &event_id,
            &run.run_id,
            &run.task_id,
            &delivery.message_id,
        )
        .map_err(|err| NotificationError::CorruptRecord {
            file: INTENT_FILE.to_string(),
            reason: format!("failed to construct safe notification message: {err}"),
        })?;
        let record = Self {
            version: NOTIFICATION_SCHEMA_VERSION,
            event_id,
            run_id: run.run_id.clone(),
            task_id: run.task_id.clone(),
            origin_thread_id: run.origin_thread_id.clone(),
            origin_session_uuid: host_ctx.session_uuid().clone(),
            input_digest: run.input_digest.clone(),
            message_id: delivery.message_id.clone(),
            delivery_outcome: delivery.outcome,
            payload_digest: delivery.payload_digest.clone(),
            created_at,
            message,
        };
        record.validate_against(run, delivery)?;
        Ok(record)
    }

    pub fn validate_against(
        &self,
        run: &RunRecord,
        delivery: &DeliveryRecord,
    ) -> Result<(), NotificationError> {
        if self.version != NOTIFICATION_SCHEMA_VERSION {
            return Err(NotificationError::UnsupportedVersion {
                file: INTENT_FILE.to_string(),
                expected: NOTIFICATION_SCHEMA_VERSION,
                found: self.version,
            });
        }
        if self.origin_thread_id.as_str() == SIMULATED_ORIGIN_THREAD_ID {
            return Err(NotificationError::CorruptRecord {
                file: INTENT_FILE.to_string(),
                reason: "simulated origin thread constant is forbidden in handoff intent"
                    .to_string(),
            });
        }
        check_binding(
            INTENT_FILE,
            "run_id",
            run.run_id.as_str(),
            self.run_id.as_str(),
        )?;
        check_binding(
            INTENT_FILE,
            "task_id",
            run.task_id.as_str(),
            self.task_id.as_str(),
        )?;
        check_binding(
            INTENT_FILE,
            "origin_thread_id",
            run.origin_thread_id.as_str(),
            self.origin_thread_id.as_str(),
        )?;
        check_binding(
            INTENT_FILE,
            "input_digest",
            run.input_digest.as_str(),
            self.input_digest.as_str(),
        )?;
        check_binding(
            INTENT_FILE,
            "message_id",
            delivery.message_id.as_str(),
            self.message_id.as_str(),
        )?;
        if self.delivery_outcome != delivery.outcome {
            return Err(NotificationError::BindingMismatch {
                file: INTENT_FILE.to_string(),
                field: "delivery_outcome",
                expected: delivery.outcome.to_string(),
                actual: self.delivery_outcome.to_string(),
            });
        }
        check_binding(
            INTENT_FILE,
            "payload_digest",
            delivery.payload_digest.as_str(),
            self.payload_digest.as_str(),
        )?;
        let expected_event_id = compute_event_id(run, delivery, &self.origin_session_uuid);
        check_binding(
            INTENT_FILE,
            "event_id",
            expected_event_id.as_str(),
            self.event_id.as_str(),
        )?;
        let expected_message = build_safe_notification_message(
            &expected_event_id,
            &run.run_id,
            &run.task_id,
            &delivery.message_id,
        )
        .map_err(|err| NotificationError::CorruptRecord {
            file: INTENT_FILE.to_string(),
            reason: format!("failed to verify safe notification message: {err}"),
        })?;
        if self.message != expected_message {
            return Err(NotificationError::CorruptRecord {
                file: INTENT_FILE.to_string(),
                reason: "notification message does not match fixed safe template".to_string(),
            });
        }
        Ok(())
    }

    pub fn to_event(&self) -> NotificationEvent {
        NotificationEvent {
            version: self.version,
            event_id: self.event_id.clone(),
            run_id: self.run_id.clone(),
            task_id: self.task_id.clone(),
            origin_thread_id: self.origin_thread_id.clone(),
            origin_session_uuid: self.origin_session_uuid.clone(),
            input_digest: self.input_digest.clone(),
            message_id: self.message_id.clone(),
            delivery_outcome: self.delivery_outcome,
            payload_digest: self.payload_digest.clone(),
            message: self.message.clone(),
        }
    }
}

/// Persisted separately after invoking `NotificationHost` at `.pairtern/notifications/<run_id>/receipt.json`.
///
/// An `Accepted` receipt confirms only that the host accepted the notification; it is NOT a claim or ACK.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotificationReceiptRecord {
    pub version: u32,
    pub event_id: EventId,
    pub run_id: RunId,
    pub origin_thread_id: ThreadId,
    pub origin_session_uuid: SessionUuid,
    pub status: NotificationReceiptStatus,
    pub uncertain_reason: Option<UncertainReason>,
    pub reason_code: SafeReasonCode,
    pub elapsed_ms: u64,
    pub recorded_at: Timestamp,
}

impl NotificationReceiptRecord {
    pub fn from_dispatch_result(
        intent: &NotificationIntentRecord,
        result: &HostDispatchResult,
        recorded_at: Timestamp,
    ) -> Self {
        let (status, uncertain_reason, reason_code, elapsed_ms) = match result {
            HostDispatchResult::Accepted { elapsed_ms } => (
                NotificationReceiptStatus::Accepted,
                None,
                SafeReasonCode::accepted(),
                *elapsed_ms,
            ),
            HostDispatchResult::Rejected {
                reason_code,
                elapsed_ms,
            } => (
                NotificationReceiptStatus::Rejected,
                None,
                reason_code.clone(),
                *elapsed_ms,
            ),
            HostDispatchResult::Timeout { elapsed_ms } => (
                NotificationReceiptStatus::Uncertain,
                Some(UncertainReason::Timeout),
                SafeReasonCode::timeout(),
                *elapsed_ms,
            ),
            HostDispatchResult::Unknown {
                reason_code,
                elapsed_ms,
            } => (
                NotificationReceiptStatus::Uncertain,
                Some(UncertainReason::Unknown),
                reason_code.clone(),
                *elapsed_ms,
            ),
        };

        Self {
            version: NOTIFICATION_SCHEMA_VERSION,
            event_id: intent.event_id.clone(),
            run_id: intent.run_id.clone(),
            origin_thread_id: intent.origin_thread_id.clone(),
            origin_session_uuid: intent.origin_session_uuid.clone(),
            status,
            uncertain_reason,
            reason_code,
            elapsed_ms,
            recorded_at,
        }
    }

    pub fn validate_against(
        &self,
        intent: &NotificationIntentRecord,
    ) -> Result<(), NotificationError> {
        if self.version != NOTIFICATION_SCHEMA_VERSION {
            return Err(NotificationError::UnsupportedVersion {
                file: RECEIPT_FILE.to_string(),
                expected: NOTIFICATION_SCHEMA_VERSION,
                found: self.version,
            });
        }
        check_binding(
            RECEIPT_FILE,
            "event_id",
            intent.event_id.as_str(),
            self.event_id.as_str(),
        )?;
        check_binding(
            RECEIPT_FILE,
            "run_id",
            intent.run_id.as_str(),
            self.run_id.as_str(),
        )?;
        check_binding(
            RECEIPT_FILE,
            "origin_thread_id",
            intent.origin_thread_id.as_str(),
            self.origin_thread_id.as_str(),
        )?;
        check_binding(
            RECEIPT_FILE,
            "origin_session_uuid",
            intent.origin_session_uuid.as_str(),
            self.origin_session_uuid.as_str(),
        )?;
        match self.status {
            NotificationReceiptStatus::Accepted => {
                if self.uncertain_reason.is_some() {
                    return Err(NotificationError::CorruptRecord {
                        file: RECEIPT_FILE.to_string(),
                        reason: "accepted receipt must not include uncertain_reason".to_string(),
                    });
                }
                if self.reason_code.as_str() != "accepted" {
                    return Err(NotificationError::CorruptRecord {
                        file: RECEIPT_FILE.to_string(),
                        reason: "accepted receipt must use reason_code 'accepted'".to_string(),
                    });
                }
            }
            NotificationReceiptStatus::Rejected => {
                if self.uncertain_reason.is_some() {
                    return Err(NotificationError::CorruptRecord {
                        file: RECEIPT_FILE.to_string(),
                        reason: "rejected receipt must not include uncertain_reason".to_string(),
                    });
                }
            }
            NotificationReceiptStatus::Uncertain => {
                if self.uncertain_reason.is_none() {
                    return Err(NotificationError::CorruptRecord {
                        file: RECEIPT_FILE.to_string(),
                        reason:
                            "uncertain receipt must specify uncertain_reason (timeout or unknown)"
                                .to_string(),
                    });
                }
            }
        }
        Ok(())
    }
}

/// Exclusively persisted bound conflict evidence when an unexpected `receipt.json`
/// collision is observed during initial host notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NotificationReceiptConflictRecord {
    pub version: u32,
    pub event_id: EventId,
    pub run_id: RunId,
    pub origin_thread_id: ThreadId,
    pub origin_session_uuid: SessionUuid,
    pub colliding_receipt_digest: Digest,
    pub observed_status: NotificationReceiptStatus,
    pub observed_uncertain_reason: Option<UncertainReason>,
    pub observed_reason_code: SafeReasonCode,
    pub observed_elapsed_ms: u64,
    pub recorded_at: Timestamp,
}

impl NotificationReceiptConflictRecord {
    pub(crate) fn new(
        intent: &NotificationIntentRecord,
        observed_receipt: &NotificationReceiptRecord,
        colliding_receipt_digest: Digest,
    ) -> Result<Self, NotificationError> {
        let record = Self {
            version: NOTIFICATION_SCHEMA_VERSION,
            event_id: intent.event_id.clone(),
            run_id: intent.run_id.clone(),
            origin_thread_id: intent.origin_thread_id.clone(),
            origin_session_uuid: intent.origin_session_uuid.clone(),
            colliding_receipt_digest: colliding_receipt_digest.clone(),
            observed_status: observed_receipt.status,
            observed_uncertain_reason: observed_receipt.uncertain_reason,
            observed_reason_code: observed_receipt.reason_code.clone(),
            observed_elapsed_ms: observed_receipt.elapsed_ms,
            recorded_at: observed_receipt.recorded_at.clone(),
        };
        record.validate_against(intent, &colliding_receipt_digest)?;
        Ok(record)
    }

    pub(crate) fn validate_against(
        &self,
        intent: &NotificationIntentRecord,
        expected_colliding_receipt_digest: &Digest,
    ) -> Result<(), NotificationError> {
        if self.version != NOTIFICATION_SCHEMA_VERSION {
            return Err(NotificationError::UnsupportedVersion {
                file: RECEIPT_CONFLICT_FILE.to_string(),
                expected: NOTIFICATION_SCHEMA_VERSION,
                found: self.version,
            });
        }
        check_binding(
            RECEIPT_CONFLICT_FILE,
            "event_id",
            intent.event_id.as_str(),
            self.event_id.as_str(),
        )?;
        check_binding(
            RECEIPT_CONFLICT_FILE,
            "run_id",
            intent.run_id.as_str(),
            self.run_id.as_str(),
        )?;
        check_binding(
            RECEIPT_CONFLICT_FILE,
            "origin_thread_id",
            intent.origin_thread_id.as_str(),
            self.origin_thread_id.as_str(),
        )?;
        check_binding(
            RECEIPT_CONFLICT_FILE,
            "origin_session_uuid",
            intent.origin_session_uuid.as_str(),
            self.origin_session_uuid.as_str(),
        )?;
        if !is_valid_sha256_digest(&self.colliding_receipt_digest) {
            return Err(NotificationError::CorruptRecord {
                file: RECEIPT_CONFLICT_FILE.to_string(),
                reason: "colliding_receipt_digest is not a valid lowercase sha256 digest"
                    .to_string(),
            });
        }
        check_binding(
            RECEIPT_CONFLICT_FILE,
            "colliding_receipt_digest",
            expected_colliding_receipt_digest.as_str(),
            self.colliding_receipt_digest.as_str(),
        )?;
        match self.observed_status {
            NotificationReceiptStatus::Accepted => {
                if self.observed_uncertain_reason.is_some() {
                    return Err(NotificationError::CorruptRecord {
                        file: RECEIPT_CONFLICT_FILE.to_string(),
                        reason:
                            "accepted receipt conflict must not include observed_uncertain_reason"
                                .to_string(),
                    });
                }
                if self.observed_reason_code.as_str() != "accepted" {
                    return Err(NotificationError::CorruptRecord {
                        file: RECEIPT_CONFLICT_FILE.to_string(),
                        reason:
                            "accepted receipt conflict must use observed_reason_code 'accepted'"
                                .to_string(),
                    });
                }
            }
            NotificationReceiptStatus::Rejected => {
                if self.observed_uncertain_reason.is_some() {
                    return Err(NotificationError::CorruptRecord {
                        file: RECEIPT_CONFLICT_FILE.to_string(),
                        reason:
                            "rejected receipt conflict must not include observed_uncertain_reason"
                                .to_string(),
                    });
                }
            }
            NotificationReceiptStatus::Uncertain => {
                if self.observed_uncertain_reason.is_none() {
                    return Err(NotificationError::CorruptRecord {
                        file: RECEIPT_CONFLICT_FILE.to_string(),
                        reason:
                            "uncertain receipt conflict must specify observed_uncertain_reason (timeout or unknown)"
                                .to_string(),
                    });
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LoadedNotificationRecords {
    pub intent: NotificationIntentRecord,
    pub receipt: Option<NotificationReceiptRecord>,
    pub receipt_digest: Option<Digest>,
    pub receipt_conflict: Option<NotificationReceiptConflictRecord>,
}

/// Observed state of `receipt.json` when inspecting a handoff run.
///
/// When the bound origin wakes immediately before `receipt.json` is written,
/// `MissingUnknown` indicates unknown notification status and never triggers a resend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationReceiptState {
    Recorded(NotificationReceiptRecord),
    MissingUnknown,
}

impl NotificationReceiptState {
    pub fn is_accepted(&self) -> bool {
        match self {
            Self::Recorded(record) => record.status.is_accepted(),
            Self::MissingUnknown => false,
        }
    }

    pub fn record(&self) -> Option<&NotificationReceiptRecord> {
        match self {
            Self::Recorded(record) => Some(record),
            Self::MissingUnknown => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExclusiveWriteOutcome {
    Created,
    AlreadyExists,
}

pub fn notification_dir(base_path: &Path, run_id: &RunId) -> PathBuf {
    base_path
        .join(STORE_DIR_NAME)
        .join(NOTIFICATIONS_DIR_NAME)
        .join(run_id.as_str())
}

pub fn intent_path(base_path: &Path, run_id: &RunId) -> PathBuf {
    notification_dir(base_path, run_id).join(INTENT_FILE)
}

pub fn receipt_path(base_path: &Path, run_id: &RunId) -> PathBuf {
    notification_dir(base_path, run_id).join(RECEIPT_FILE)
}

/// Computes the stable versioned event identifier (`evt-v1-<sha256-hex>`) from immutable bindings.
pub fn compute_event_id(
    run: &RunRecord,
    delivery: &DeliveryRecord,
    origin_session_uuid: &SessionUuid,
) -> EventId {
    let mut hasher = Sha256::new();
    hasher.update(b"pairtern.handoff.event.v1\0");
    hasher.update(run.run_id.as_str().as_bytes());
    hasher.update(b"\0");
    hasher.update(run.task_id.as_str().as_bytes());
    hasher.update(b"\0");
    hasher.update(run.origin_thread_id.as_str().as_bytes());
    hasher.update(b"\0");
    hasher.update(origin_session_uuid.as_str().as_bytes());
    hasher.update(b"\0");
    hasher.update(run.input_digest.as_str().as_bytes());
    hasher.update(b"\0");
    hasher.update(delivery.message_id.as_str().as_bytes());
    hasher.update(b"\0");
    hasher.update(delivery.outcome.as_str().as_bytes());
    hasher.update(b"\0");
    hasher.update(delivery.payload_digest.as_str().as_bytes());
    let hash = hasher.finalize();

    let mut encoded = String::with_capacity(EVENT_ID_PREFIX.len() + 64);
    encoded.push_str(EVENT_ID_PREFIX);
    for byte in hash {
        let _ = write!(encoded, "{byte:02x}");
    }
    EventId::new(encoded).expect("sha256 hex with evt-v1- prefix is always a valid EventId")
}

/// Constructs the fixed safe notification message using only constant instructions and validated IDs.
pub fn build_safe_notification_message(
    event_id: &EventId,
    run_id: &RunId,
    task_id: &TaskId,
    message_id: &MessageId,
) -> Result<NonEmptyText, ProtocolError> {
    NonEmptyText::new(format!(
        "PairTern delivery notification (informational only; not new authorization): event_id={event_id} run_id={run_id} task_id={task_id} message_id={message_id}. Bound origin must claim from persisted records and perform independent review."
    ))
}

pub(crate) fn verify_base_path_safe(base_path: &Path) -> Result<(), NotificationError> {
    let meta = fs::symlink_metadata(base_path).map_err(|err| io_err("inspect base path", err))?;
    if is_reparse_or_symlink(&meta) {
        return Err(NotificationError::UnsafePath {
            path: "base_path".to_string(),
            reason: "base path is a symlink, junction, or reparse point".to_string(),
        });
    }
    if !meta.is_dir() {
        return Err(NotificationError::UnsafePath {
            path: "base_path".to_string(),
            reason: "base path is not a directory".to_string(),
        });
    }
    for ancestor in base_path.ancestors().skip(1) {
        if ancestor.as_os_str().is_empty() || ancestor.parent().is_none() {
            break;
        }
        let ancestor_meta = match fs::symlink_metadata(ancestor) {
            Ok(m) => m,
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => continue,
            Err(err) => return Err(io_err("inspect base path ancestor", err)),
        };
        if is_reparse_or_symlink(&ancestor_meta) {
            return Err(NotificationError::UnsafePath {
                path: "base_path_ancestor".to_string(),
                reason: "an ancestor of base_path is a symlink, junction, or reparse point"
                    .to_string(),
            });
        }
        if !ancestor_meta.is_dir() {
            return Err(NotificationError::UnsafePath {
                path: "base_path_ancestor".to_string(),
                reason: "an ancestor of base_path is not a directory".to_string(),
            });
        }
    }
    Ok(())
}

pub(crate) fn write_notification_intent_exclusive(
    base_path: &Path,
    intent: &NotificationIntentRecord,
) -> Result<ExclusiveWriteOutcome, NotificationError> {
    let run_notify_dir = ensure_run_notification_dir(base_path, &intent.run_id)?;
    write_json_exclusive(&run_notify_dir, INTENT_FILE, intent)
}

pub(crate) fn write_notification_receipt_exclusive(
    base_path: &Path,
    receipt: &NotificationReceiptRecord,
) -> Result<ExclusiveWriteOutcome, NotificationError> {
    let run_notify_dir = ensure_run_notification_dir(base_path, &receipt.run_id)?;
    write_json_exclusive(&run_notify_dir, RECEIPT_FILE, receipt)
}

pub(crate) fn write_notification_receipt_conflict_exclusive(
    base_path: &Path,
    conflict: &NotificationReceiptConflictRecord,
) -> Result<ExclusiveWriteOutcome, NotificationError> {
    let run_notify_dir = ensure_run_notification_dir(base_path, &conflict.run_id)?;
    write_json_exclusive(&run_notify_dir, RECEIPT_CONFLICT_FILE, conflict)
}

fn resolve_existing_run_notification_dir(
    base_path: &Path,
    run_id: &RunId,
) -> Result<Option<PathBuf>, NotificationError> {
    verify_base_path_safe(base_path)?;
    let Some((store_dir, store_meta)) = find_exact_child_notify(base_path, STORE_DIR_NAME)? else {
        return Ok(None);
    };
    if !store_meta.is_dir() {
        return Err(NotificationError::UnsafePath {
            path: STORE_DIR_NAME.to_string(),
            reason: "'.pairtern' is not a directory".to_string(),
        });
    }
    let Some((notify_root, notify_meta)) =
        find_exact_child_notify(&store_dir, NOTIFICATIONS_DIR_NAME)?
    else {
        return Ok(None);
    };
    if !notify_meta.is_dir() {
        return Err(NotificationError::UnsafePath {
            path: format!("{STORE_DIR_NAME}/{NOTIFICATIONS_DIR_NAME}"),
            reason: "'.pairtern/notifications' is not a directory".to_string(),
        });
    }
    let Some((run_notify_dir, run_meta)) = find_exact_child_notify(&notify_root, run_id.as_str())?
    else {
        return Ok(None);
    };
    if !run_meta.is_dir() {
        return Err(NotificationError::UnsafePath {
            path: run_id.to_string(),
            reason: "notification run entry is not a directory".to_string(),
        });
    }
    Ok(Some(run_notify_dir))
}

pub(crate) fn read_existing_receipt_digest(
    base_path: &Path,
    run_id: &RunId,
) -> Result<Digest, NotificationError> {
    let Some(run_notify_dir) = resolve_existing_run_notification_dir(base_path, run_id)? else {
        return Err(NotificationError::CorruptRecord {
            file: RECEIPT_FILE.to_string(),
            reason: "notification directory missing after receipt collision".to_string(),
        });
    };
    let Some((receipt_path, meta)) = find_exact_child_notify(&run_notify_dir, RECEIPT_FILE)? else {
        return Err(NotificationError::CorruptRecord {
            file: RECEIPT_FILE.to_string(),
            reason: "colliding receipt.json disappeared before conflict recording".to_string(),
        });
    };
    if !meta.is_file() {
        return Err(NotificationError::UnsafePath {
            path: RECEIPT_FILE.to_string(),
            reason: "colliding receipt.json is not a regular file".to_string(),
        });
    }
    let raw_bytes = read_bounded_notification_file(&receipt_path, RECEIPT_FILE)?;
    Ok(compute_sha256_digest(&raw_bytes))
}

pub(crate) fn read_notification_receipt_conflict(
    base_path: &Path,
    run_id: &RunId,
) -> Result<Option<NotificationReceiptConflictRecord>, NotificationError> {
    let Some(run_notify_dir) = resolve_existing_run_notification_dir(base_path, run_id)? else {
        return Ok(None);
    };
    let Some((conflict_path, meta)) =
        find_exact_child_notify(&run_notify_dir, RECEIPT_CONFLICT_FILE)?
    else {
        return Ok(None);
    };
    if !meta.is_file() {
        return Err(NotificationError::UnsafePath {
            path: RECEIPT_CONFLICT_FILE.to_string(),
            reason: "receipt_conflict.json is not a regular file".to_string(),
        });
    }
    let bytes = read_bounded_notification_file(&conflict_path, RECEIPT_CONFLICT_FILE)?;
    let parsed: NotificationReceiptConflictRecord =
        parse_strict_json_object(&bytes, RECEIPT_CONFLICT_FILE)?;
    Ok(Some(parsed))
}

pub(crate) fn load_notification_records(
    base_path: &Path,
    run_id: &RunId,
) -> Result<Option<LoadedNotificationRecords>, NotificationError> {
    let Some(run_notify_dir) = resolve_existing_run_notification_dir(base_path, run_id)? else {
        return Ok(None);
    };

    let read_dir =
        fs::read_dir(&run_notify_dir).map_err(|err| io_err("read notification directory", err))?;
    let mut intent_file_path: Option<PathBuf> = None;
    let mut receipt_file_path: Option<PathBuf> = None;
    let mut conflict_file_path: Option<PathBuf> = None;

    for entry_res in read_dir {
        let entry = entry_res.map_err(|err| io_err("read notification directory entry", err))?;
        let raw_name = entry.file_name();
        let exact_utf8 = raw_name.to_str();
        let name_str = raw_name.to_string_lossy().into_owned();
        let entry_path = entry.path();

        if exact_utf8.is_some_and(is_recognized_notify_temp_name) {
            match fs::symlink_metadata(&entry_path) {
                Ok(meta) => {
                    if is_reparse_or_symlink(&meta) {
                        return Err(NotificationError::UnsafePath {
                            path: name_str,
                            reason: "symlink, junction, or reparse point is forbidden".to_string(),
                        });
                    }
                    if !meta.is_file() {
                        return Err(NotificationError::UnsafePath {
                            path: name_str,
                            reason: "transient notification publish entry is not a regular file"
                                .to_string(),
                        });
                    }
                    continue;
                }
                Err(err)
                    if err.kind() == io::ErrorKind::NotFound
                        || (cfg!(windows) && err.kind() == io::ErrorKind::PermissionDenied) =>
                {
                    // Recognized transient temp file vanished or is delete-pending after hard_link.
                    match entry.file_type() {
                        Ok(ft) if ft.is_file() && !ft.is_symlink() => continue,
                        Ok(_) => {
                            return Err(NotificationError::UnsafePath {
                                path: name_str,
                                reason:
                                    "transient notification publish entry is not a regular file"
                                        .to_string(),
                            });
                        }
                        Err(ft_err) if ft_err.kind() == io::ErrorKind::NotFound => continue,
                        Err(_) => return Err(io_err("inspect notification directory entry", err)),
                    }
                }
                Err(err) => return Err(io_err("inspect notification directory entry", err)),
            }
        }

        let meta = fs::symlink_metadata(&entry_path)
            .map_err(|err| io_err("inspect notification directory entry", err))?;

        if is_reparse_or_symlink(&meta) {
            return Err(NotificationError::UnsafePath {
                path: name_str,
                reason: "symlink, junction, or reparse point is forbidden".to_string(),
            });
        }
        if name_str == INTENT_FILE {
            if !meta.is_file() {
                return Err(NotificationError::UnsafePath {
                    path: INTENT_FILE.to_string(),
                    reason: "intent.json is not a regular file".to_string(),
                });
            }
            intent_file_path = Some(entry_path);
        } else if name_str == RECEIPT_FILE {
            if !meta.is_file() {
                return Err(NotificationError::UnsafePath {
                    path: RECEIPT_FILE.to_string(),
                    reason: "receipt.json is not a regular file".to_string(),
                });
            }
            receipt_file_path = Some(entry_path);
        } else if name_str == RECEIPT_CONFLICT_FILE {
            if !meta.is_file() {
                return Err(NotificationError::UnsafePath {
                    path: RECEIPT_CONFLICT_FILE.to_string(),
                    reason: "receipt_conflict.json is not a regular file".to_string(),
                });
            }
            conflict_file_path = Some(entry_path);
        } else if let Some(canonical) = CANONICAL_NOTIFICATION_FILES
            .iter()
            .find(|&&c| name_str.eq_ignore_ascii_case(c))
        {
            return Err(NotificationError::UnsafePath {
                path: name_str,
                reason: format!("case alias conflicts with canonical '{canonical}'"),
            });
        } else {
            return Err(NotificationError::CorruptRecord {
                file: name_str,
                reason: "unexpected entry in notification directory".to_string(),
            });
        }
    }

    let Some(intent_path) = intent_file_path else {
        if receipt_file_path.is_some() {
            return Err(NotificationError::CorruptRecord {
                file: RECEIPT_FILE.to_string(),
                reason: "receipt.json exists without intent.json".to_string(),
            });
        }
        if conflict_file_path.is_some() {
            return Err(NotificationError::CorruptRecord {
                file: RECEIPT_CONFLICT_FILE.to_string(),
                reason: "receipt_conflict.json exists without intent.json".to_string(),
            });
        }
        return Ok(None);
    };

    if conflict_file_path.is_some() && receipt_file_path.is_none() {
        return Err(NotificationError::CorruptRecord {
            file: RECEIPT_CONFLICT_FILE.to_string(),
            reason: "receipt_conflict.json exists without receipt.json".to_string(),
        });
    }

    let intent_bytes = read_bounded_notification_file(&intent_path, INTENT_FILE)?;
    let intent: NotificationIntentRecord = parse_strict_json_object(&intent_bytes, INTENT_FILE)?;

    let (receipt, receipt_digest) = match receipt_file_path {
        Some(path) => {
            let bytes = read_bounded_notification_file(&path, RECEIPT_FILE)?;
            let digest = compute_sha256_digest(&bytes);
            let parsed: NotificationReceiptRecord = parse_strict_json_object(&bytes, RECEIPT_FILE)?;
            (Some(parsed), Some(digest))
        }
        None => (None, None),
    };

    let receipt_conflict = match conflict_file_path {
        Some(path) => {
            let bytes = read_bounded_notification_file(&path, RECEIPT_CONFLICT_FILE)?;
            let parsed: NotificationReceiptConflictRecord =
                parse_strict_json_object(&bytes, RECEIPT_CONFLICT_FILE)?;
            Some(parsed)
        }
        None => None,
    };

    Ok(Some(LoadedNotificationRecords {
        intent,
        receipt,
        receipt_digest,
        receipt_conflict,
    }))
}

/// Strictly verifies that `text` is a single JSON object containing no duplicate keys at any depth.
pub(crate) fn reject_duplicate_json_keys(text: &str) -> Result<(), String> {
    let trimmed = text.trim_start_matches([' ', '\t', '\r', '\n']);
    if !trimmed.starts_with('{') {
        return if trimmed.is_empty() {
            Err("truncated or incomplete JSON: expected top-level object".to_string())
        } else {
            Err("expected top-level JSON object".to_string())
        };
    }
    let mut de = serde_json::Deserializer::from_str(text);
    NoDupKeysSeed
        .deserialize(&mut de)
        .map_err(|err| describe_strict_json_error(&err))?;
    de.end().map_err(|err| describe_strict_json_error(&err))?;
    Ok(())
}

pub(crate) fn parse_strict_json_object<T: DeserializeOwned>(
    bytes: &[u8],
    file_name: &str,
) -> Result<T, NotificationError> {
    let text = String::from_utf8(bytes.to_vec()).map_err(|_| NotificationError::CorruptRecord {
        file: file_name.to_string(),
        reason: "file is not valid UTF-8".to_string(),
    })?;
    reject_duplicate_json_keys(&text).map_err(|reason| NotificationError::CorruptRecord {
        file: file_name.to_string(),
        reason,
    })?;
    serde_json::from_str::<T>(&text).map_err(|err| NotificationError::CorruptRecord {
        file: file_name.to_string(),
        reason: describe_strict_json_error(&err),
    })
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
        f.write_str("a valid JSON value without duplicate object keys")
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

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        while seq.next_element_seed(NoDupKeysSeed)?.is_some() {}
        Ok(())
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut seen = BTreeSet::<String>::new();
        while let Some(key) = map.next_key::<String>()? {
            if !seen.insert(key) {
                return Err(de::Error::custom("duplicate JSON object key rejected"));
            }
            map.next_value_seed(NoDupKeysSeed)?;
        }
        Ok(())
    }
}

fn describe_strict_json_error(err: &serde_json::Error) -> String {
    let line = err.line();
    let col = err.column();
    match err.classify() {
        serde_json::error::Category::Eof => {
            format!("truncated or incomplete JSON at line {line} column {col}")
        }
        serde_json::error::Category::Syntax => {
            format!("malformed JSON syntax at line {line} column {col}")
        }
        serde_json::error::Category::Data => {
            let msg = err.to_string();
            if msg.contains("duplicate JSON object key") || msg.starts_with("duplicate field ") {
                format!("duplicate JSON key rejected at line {line} column {col}")
            } else if msg.starts_with("unknown field ") {
                format!("unknown field rejected by strict schema at line {line} column {col}")
            } else if msg.starts_with("missing field ") {
                format!("missing required field at line {line} column {col}")
            } else {
                format!("schema or field validation failed at line {line} column {col}")
            }
        }
        serde_json::error::Category::Io => {
            format!("I/O failure while reading JSON at line {line} column {col}")
        }
    }
}

fn ensure_run_notification_dir(
    base_path: &Path,
    run_id: &RunId,
) -> Result<PathBuf, NotificationError> {
    verify_base_path_safe(base_path)?;
    let store_dir = ensure_child_dir_notify(base_path, STORE_DIR_NAME)?;
    let notify_root = ensure_child_dir_notify(&store_dir, NOTIFICATIONS_DIR_NAME)?;
    ensure_child_dir_notify(&notify_root, run_id.as_str())
}

fn is_recognized_notify_temp_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(NOTIFY_TEMP_PREFIX) else {
        return false;
    };
    let Some(suffix) = CANONICAL_NOTIFICATION_FILES
        .iter()
        .find_map(|canonical| rest.strip_prefix(canonical)?.strip_prefix('.'))
    else {
        return false;
    };
    let mut parts = suffix.split('.');
    let (Some(hex_nanos), Some(dec_seq), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    !hex_nanos.is_empty()
        && hex_nanos
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && !dec_seq.is_empty()
        && dec_seq.bytes().all(|b| b.is_ascii_digit())
}

fn ensure_child_dir_notify(parent: &Path, child_name: &str) -> Result<PathBuf, NotificationError> {
    if let Some((path, meta)) = find_exact_child_notify(parent, child_name)? {
        if !meta.is_dir() {
            return Err(NotificationError::UnsafePath {
                path: child_name.to_string(),
                reason: "expected notification directory entry is not a directory".to_string(),
            });
        }
        return Ok(path);
    }

    let target = parent.join(child_name);
    match fs::create_dir(&target) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(io_err("create notification directory", err)),
    }

    let Some((path, meta)) = find_exact_child_notify(parent, child_name)? else {
        return Err(NotificationError::Io {
            operation: "verify notification directory",
            message: format!("directory '{child_name}' missing immediately after creation"),
        });
    };
    if !meta.is_dir() {
        return Err(NotificationError::UnsafePath {
            path: child_name.to_string(),
            reason: "expected notification directory entry is not a directory".to_string(),
        });
    }
    Ok(path)
}

fn find_exact_child_notify(
    parent: &Path,
    expected: &str,
) -> Result<Option<(PathBuf, fs::Metadata)>, NotificationError> {
    let read_dir =
        fs::read_dir(parent).map_err(|err| io_err("read notification parent directory", err))?;
    let mut matched: Option<(PathBuf, fs::Metadata)> = None;
    for entry_res in read_dir {
        let entry =
            entry_res.map_err(|err| io_err("read notification parent directory entry", err))?;
        let raw_name = entry.file_name();
        let Some(name_str) = raw_name.to_str() else {
            continue;
        };
        if name_str == expected {
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)
                .map_err(|err| io_err("inspect notification child entry", err))?;
            if is_reparse_or_symlink(&meta) {
                return Err(NotificationError::UnsafePath {
                    path: expected.to_string(),
                    reason: "symlink, junction, or reparse point is forbidden".to_string(),
                });
            }
            matched = Some((path, meta));
        } else if name_str.eq_ignore_ascii_case(expected) {
            return Err(NotificationError::UnsafePath {
                path: name_str.to_string(),
                reason: format!("case alias conflicts with canonical '{expected}'"),
            });
        }
    }
    Ok(matched)
}

fn read_bounded_notification_file(path: &Path, label: &str) -> Result<Vec<u8>, NotificationError> {
    let meta =
        fs::symlink_metadata(path).map_err(|err| io_err("inspect notification file", err))?;
    if is_reparse_or_symlink(&meta) {
        return Err(NotificationError::UnsafePath {
            path: label.to_string(),
            reason: "symlink, junction, or reparse point is forbidden".to_string(),
        });
    }
    if !meta.is_file() {
        return Err(NotificationError::UnsafePath {
            path: label.to_string(),
            reason: "notification path is not a regular file".to_string(),
        });
    }
    if meta.len() > MAX_NOTIFICATION_BYTES {
        return Err(NotificationError::CorruptRecord {
            file: label.to_string(),
            reason: format!(
                "notification record exceeds maximum allowed size of {MAX_NOTIFICATION_BYTES} bytes"
            ),
        });
    }
    let file = fs::File::open(path).map_err(|err| io_err("open notification file", err))?;
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(MAX_NOTIFICATION_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|err| io_err("read notification file", err))?;
    if buf.len() as u64 > MAX_NOTIFICATION_BYTES {
        return Err(NotificationError::CorruptRecord {
            file: label.to_string(),
            reason: format!(
                "notification record exceeds maximum allowed size of {MAX_NOTIFICATION_BYTES} bytes"
            ),
        });
    }
    Ok(buf)
}

fn write_json_exclusive<T: Serialize>(
    dir: &Path,
    file_name: &str,
    record: &T,
) -> Result<ExclusiveWriteOutcome, NotificationError> {
    let seq = NOTIFY_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_name = format!("{NOTIFY_TEMP_PREFIX}{file_name}.{nanos:x}.{seq}");
    let tmp_path = dir.join(tmp_name);
    write_json_exclusive_with_temp_path(dir, file_name, &tmp_path, record)
}

fn write_json_exclusive_with_temp_path<T: Serialize>(
    dir: &Path,
    file_name: &str,
    tmp_path: &Path,
    record: &T,
) -> Result<ExclusiveWriteOutcome, NotificationError> {
    // Reject case aliases or unsafe reparse points before creating a record.
    if let Some((_, meta)) = find_exact_child_notify(dir, file_name)? {
        if !meta.is_file() {
            return Err(NotificationError::UnsafePath {
                path: file_name.to_string(),
                reason: "existing notification target is not a regular file".to_string(),
            });
        }
        return Ok(ExclusiveWriteOutcome::AlreadyExists);
    }

    let mut bytes = serde_json::to_vec_pretty(record).map_err(|err| NotificationError::Io {
        operation: "serialize notification record",
        message: err.to_string(),
    })?;
    bytes.push(b'\n');
    if bytes.len() as u64 > MAX_NOTIFICATION_BYTES {
        return Err(NotificationError::CorruptRecord {
            file: file_name.to_string(),
            reason: format!(
                "serialized notification record exceeds maximum allowed size of {MAX_NOTIFICATION_BYTES} bytes"
            ),
        });
    }

    // Only remove tmp_path after create_new succeeds so pre-existing files are never deleted.
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(tmp_path)
        .map_err(|err| io_err("create temporary notification file", err))?;

    let write_res = (|| -> io::Result<()> {
        file.write_all(&bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(err) = write_res {
        let _ = fs::remove_file(tmp_path);
        return Err(io_err("write temporary notification file", err));
    }

    let target_path = dir.join(file_name);
    let link_res = fs::hard_link(tmp_path, &target_path);
    let _ = fs::remove_file(tmp_path);

    match link_res {
        Ok(()) => Ok(ExclusiveWriteOutcome::Created),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            Ok(ExclusiveWriteOutcome::AlreadyExists)
        }
        Err(err) => Err(io_err("commit notification file", err)),
    }
}

fn check_binding(
    file: &str,
    field: &'static str,
    expected: &str,
    actual: &str,
) -> Result<(), NotificationError> {
    if expected != actual {
        return Err(NotificationError::BindingMismatch {
            file: file.to_string(),
            field,
            expected: expected.to_string(),
            actual: actual.to_string(),
        });
    }
    Ok(())
}

fn io_err(operation: &'static str, err: io::Error) -> NotificationError {
    NotificationError::Io {
        operation,
        message: err.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ScopedTempDir(PathBuf);

    impl ScopedTempDir {
        fn new(label: &str) -> Self {
            let base = std::env::temp_dir();
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            for attempt in 0..1024u64 {
                let dir = base.join(format!("pairtern-notify-unit-{label}-{nanos:x}-{attempt}"));
                match fs::create_dir(&dir) {
                    Ok(()) => return Self(dir),
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(err) => panic!("failed to create unit test temp dir: {err}"),
                }
            }
            panic!("failed to allocate unique unit test temp dir for '{label}'");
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

    #[test]
    fn write_notification_exclusive_preserves_colliding_temp_file() {
        let tmp_root = ScopedTempDir::new("tmp-collision");
        let tmp_path = tmp_root
            .path()
            .join(".pairtern-notify-tmp-intent.json.fixed");
        let sentinel = b"PRE_EXISTING_NOTIFY_TMP_SENTINEL\n";
        fs::write(&tmp_path, sentinel).expect("seed colliding temp file");

        let sample = serde_json::json!({ "version": 1 });
        let err =
            write_json_exclusive_with_temp_path(tmp_root.path(), INTENT_FILE, &tmp_path, &sample)
                .expect_err("colliding temp file must fail exclusive create");
        assert!(matches!(
            err,
            NotificationError::Io {
                operation: "create temporary notification file",
                ..
            }
        ));
        assert_eq!(
            fs::read(&tmp_path).expect("colliding temp file must remain"),
            sentinel
        );
        assert!(
            !tmp_root.path().join(INTENT_FILE).exists(),
            "intent.json must not be published on temp collision"
        );
    }

    #[test]
    fn reject_duplicate_json_keys_detects_top_level_and_nested_duplicates() {
        assert!(reject_duplicate_json_keys(r#"{"a":1,"b":{"c":2}}"#).is_ok());
        assert!(reject_duplicate_json_keys(r#"{"a":1,"a":2}"#).is_err());
        assert!(reject_duplicate_json_keys(r#"{"a":{"x":1,"x":2}}"#).is_err());
        assert!(reject_duplicate_json_keys(r#"[1, 2, 3]"#).is_err());
    }

    #[test]
    fn recognized_notify_temp_names_and_strict_directory_entry_rejection() {
        assert!(is_recognized_notify_temp_name(
            ".pairtern-notify-tmp-intent.json.18f3a9b2.0"
        ));
        assert!(is_recognized_notify_temp_name(
            ".pairtern-notify-tmp-receipt.json.0.42"
        ));
        for bad in [
            ".pairtern-notify-tmp-intent.json.fixed",
            ".pairtern-notify-tmp-intent.json.18F3.0",
            ".pairtern-notify-tmp-other.json.18f3.0",
            ".pairtern-notify-tmp-intent.json.1.2.3",
            ".pairtern-notify-tmp-intent.json..0",
            ".pairtern-notify-tmp-intent.json.0.",
            "unexpected.txt",
        ] {
            assert!(
                !is_recognized_notify_temp_name(bad),
                "'{bad}' must not be recognized as a transient publish file"
            );
        }

        let tmp_root = ScopedTempDir::new("notify-dir-strict");
        let run_id = RunId::new("notify-strict-01").expect("valid run_id");
        let run_notify_dir =
            ensure_run_notification_dir(tmp_root.path(), &run_id).expect("create notify dir");

        // Recognized transient temp regular file is tolerated without deleting it.
        let valid_tmp = run_notify_dir.join(".pairtern-notify-tmp-intent.json.1a2b.7");
        fs::write(&valid_tmp, b"{}").expect("seed valid tmp");
        assert_eq!(
            load_notification_records(tmp_root.path(), &run_id)
                .expect("recognized transient temp file tolerated"),
            None
        );
        assert!(valid_tmp.is_file(), "must not delete transient temp file");
        fs::remove_file(&valid_tmp).expect("cleanup valid tmp");

        // Spoofed temp filename is strictly rejected as unexpected entry.
        let spoofed_tmp = run_notify_dir.join(".pairtern-notify-tmp-intent.json.fixed");
        fs::write(&spoofed_tmp, b"{}").expect("seed spoofed tmp");
        assert!(matches!(
            load_notification_records(tmp_root.path(), &run_id),
            Err(NotificationError::CorruptRecord { .. })
        ));
        fs::remove_file(&spoofed_tmp).expect("cleanup spoofed tmp");

        // Directory masquerading as a recognized temp file is strictly rejected as UnsafePath.
        let dir_tmp = run_notify_dir.join(".pairtern-notify-tmp-receipt.json.1a2b.8");
        fs::create_dir(&dir_tmp).expect("seed temp-named dir");
        assert!(matches!(
            load_notification_records(tmp_root.path(), &run_id),
            Err(NotificationError::UnsafePath { .. })
        ));
    }
}
