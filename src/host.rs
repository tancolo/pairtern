use std::collections::VecDeque;
use std::fmt;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::protocol::{DeliveryOutcome, Digest, MessageId, NonEmptyText, RunId, TaskId, ThreadId};
use crate::simulation::SIMULATED_ORIGIN_THREAD_ID;

pub const EVENT_ID_PREFIX: &str = "evt-v1-";
const NIL_UUID: &str = "00000000-0000-0000-0000-000000000000";
const MAX_REASON_CODE_LEN: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostError {
    MissingSessionUuid,
    InvalidSessionUuid { reason: String },
    MissingOriginThreadId,
    InvalidOriginThreadId { reason: String },
    ForbiddenSimulatedOrigin,
    InvalidEventId { reason: String },
    InvalidReasonCode { reason: String },
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSessionUuid => write!(f, "missing required host session UUID"),
            Self::InvalidSessionUuid { reason } => {
                write!(f, "invalid host session UUID: {reason}")
            }
            Self::MissingOriginThreadId => write!(f, "missing required origin thread identifier"),
            Self::InvalidOriginThreadId { reason } => {
                write!(f, "invalid origin thread identifier: {reason}")
            }
            Self::ForbiddenSimulatedOrigin => write!(
                f,
                "simulated origin thread constant '{SIMULATED_ORIGIN_THREAD_ID}' is forbidden for handoffs"
            ),
            Self::InvalidEventId { reason } => write!(f, "invalid event_id: {reason}"),
            Self::InvalidReasonCode { reason } => write!(f, "invalid reason_code: {reason}"),
        }
    }
}

impl std::error::Error for HostError {}

/// Validated, canonical lowercase non-nil UUID representing a host session.
///
/// PairTern operates under a local trusted caller assumption and does not claim
/// to authenticate OS users; callers must inject explicit host identity on each call.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SessionUuid(String);

impl SessionUuid {
    /// Validates and normalizes an injected UUID string into canonical lowercase form.
    pub fn normalize(raw: &str) -> Result<Self, HostError> {
        if raw.is_empty() {
            return Err(HostError::MissingSessionUuid);
        }
        let normalized = validate_uuid_bytes(raw, true)?;
        Ok(Self(normalized))
    }

    /// Validates an already-canonical lowercase non-nil UUID string (used for persisted records).
    pub fn parse_canonical(raw: &str) -> Result<Self, HostError> {
        if raw.is_empty() {
            return Err(HostError::MissingSessionUuid);
        }
        let canonical = validate_uuid_bytes(raw, false)?;
        Ok(Self(canonical))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for SessionUuid {
    type Error = HostError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse_canonical(&value)
    }
}

impl From<SessionUuid> for String {
    fn from(value: SessionUuid) -> Self {
        value.0
    }
}

impl AsRef<str> for SessionUuid {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SessionUuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn validate_uuid_bytes(raw: &str, allow_uppercase: bool) -> Result<String, HostError> {
    let bytes = raw.as_bytes();
    if bytes.len() != 36 {
        return Err(HostError::InvalidSessionUuid {
            reason: "must be a 36-character hyphenated UUID (8-4-4-4-12)".to_string(),
        });
    }
    let mut normalized = String::with_capacity(36);
    for (idx, &b) in bytes.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return Err(HostError::InvalidSessionUuid {
                    reason: "must use '-' separators at canonical UUID positions".to_string(),
                });
            }
            normalized.push('-');
        } else if b.is_ascii_digit() || (b'a'..=b'f').contains(&b) {
            normalized.push(b as char);
        } else if allow_uppercase && (b'A'..=b'F').contains(&b) {
            normalized.push((b + 32) as char);
        } else if !allow_uppercase && (b'A'..=b'F').contains(&b) {
            return Err(HostError::InvalidSessionUuid {
                reason: "persisted session UUID must be canonical lowercase hex".to_string(),
            });
        } else {
            return Err(HostError::InvalidSessionUuid {
                reason: "contains non-hexadecimal characters".to_string(),
            });
        }
    }
    if normalized == NIL_UUID {
        return Err(HostError::InvalidSessionUuid {
            reason: "nil UUID (00000000-0000-0000-0000-000000000000) is forbidden".to_string(),
        });
    }
    Ok(normalized)
}

/// Stable versioned event identifier (`evt-v1-<64 lowercase hex>`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct EventId(String);

impl EventId {
    pub fn new(value: impl Into<String>) -> Result<Self, HostError> {
        let text = value.into();
        let Some(hex) = text.strip_prefix(EVENT_ID_PREFIX) else {
            return Err(HostError::InvalidEventId {
                reason: format!("must start with '{EVENT_ID_PREFIX}'"),
            });
        };
        if hex.len() != 64
            || !hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(HostError::InvalidEventId {
                reason: "must end with 64 lowercase hexadecimal characters".to_string(),
            });
        }
        Ok(Self(text))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for EventId {
    type Error = HostError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<EventId> for String {
    fn from(value: EventId) -> Self {
        value.0
    }
}

impl AsRef<str> for EventId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for EventId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Bounded ASCII reason code recorded in notification receipts.
///
/// Restricts persisted receipt metadata to short machine codes so untrusted host
/// stdout, paths, or diagnostics are never persisted into notification records.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SafeReasonCode(String);

impl SafeReasonCode {
    pub fn new(value: impl Into<String>) -> Result<Self, HostError> {
        let text = value.into();
        if text.is_empty() || text.len() > MAX_REASON_CODE_LEN {
            return Err(HostError::InvalidReasonCode {
                reason: format!("length must be between 1 and {MAX_REASON_CODE_LEN} bytes"),
            });
        }
        let bytes = text.as_bytes();
        if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
            return Err(HostError::InvalidReasonCode {
                reason: "must start with a lowercase ASCII letter or digit".to_string(),
            });
        }
        if !bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
        {
            return Err(HostError::InvalidReasonCode {
                reason: "only lowercase ASCII letters, digits, '-', and '_' are allowed"
                    .to_string(),
            });
        }
        Ok(Self(text))
    }

    pub fn accepted() -> Self {
        Self("accepted".to_string())
    }

    pub fn queue_rejected() -> Self {
        Self("queue_rejected".to_string())
    }

    pub fn timeout() -> Self {
        Self("timeout".to_string())
    }

    pub fn unknown() -> Self {
        Self("unknown".to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for SafeReasonCode {
    type Error = HostError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<SafeReasonCode> for String {
    fn from(value: SafeReasonCode) -> Self {
        value.0
    }
}

impl AsRef<str> for SafeReasonCode {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SafeReasonCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Explicit trusted host context passed into every handoff operation.
///
/// There is no globally mutable host context and no environment/session probing.
/// Callers provide the host session UUID and bound origin thread explicitly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostContext {
    session_uuid: SessionUuid,
    origin_thread_id: ThreadId,
}

impl HostContext {
    pub fn new(
        session_uuid: impl AsRef<str>,
        origin_thread_id: impl AsRef<str>,
    ) -> Result<Self, HostError> {
        let session_uuid = SessionUuid::normalize(session_uuid.as_ref())?;
        let raw_origin = origin_thread_id.as_ref();
        if raw_origin.is_empty() {
            return Err(HostError::MissingOriginThreadId);
        }
        if raw_origin == SIMULATED_ORIGIN_THREAD_ID {
            return Err(HostError::ForbiddenSimulatedOrigin);
        }
        let origin_thread_id =
            ThreadId::new(raw_origin).map_err(|err| HostError::InvalidOriginThreadId {
                reason: err.to_string(),
            })?;
        let ctx = Self {
            session_uuid,
            origin_thread_id,
        };
        ctx.validate()?;
        Ok(ctx)
    }

    pub fn from_optional(
        session_uuid: Option<&str>,
        origin_thread_id: Option<&str>,
    ) -> Result<Self, HostError> {
        let raw_uuid = session_uuid.ok_or(HostError::MissingSessionUuid)?;
        let raw_origin = origin_thread_id.ok_or(HostError::MissingOriginThreadId)?;
        Self::new(raw_uuid, raw_origin)
    }

    pub fn for_session(session_uuid: impl AsRef<str>) -> Result<Self, HostError> {
        let normalized = SessionUuid::normalize(session_uuid.as_ref())?;
        let derived_origin = format!("origin-{}", normalized.as_str());
        Self::new(normalized.as_str(), derived_origin)
    }

    pub fn session_uuid(&self) -> &SessionUuid {
        &self.session_uuid
    }

    pub fn origin_thread_id(&self) -> &ThreadId {
        &self.origin_thread_id
    }

    pub fn validate(&self) -> Result<(), HostError> {
        let _ = SessionUuid::parse_canonical(self.session_uuid.as_str())?;
        if self.origin_thread_id.as_str() == SIMULATED_ORIGIN_THREAD_ID {
            return Err(HostError::ForbiddenSimulatedOrigin);
        }
        Ok(())
    }
}

/// Safe, immutable notification event delivered to a bound origin host.
///
/// Contains only validated protocol identifiers and constant instructions.
/// Never grants new authorization and never embeds artifacts, scenario labels,
/// expected decisions, local paths, or untrusted host output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationEvent {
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
    pub message: NonEmptyText,
}

/// Outcome reported by an injectable `NotificationHost` when notifying a bound origin.
///
/// `Timeout` and `Unknown` map to `Uncertain` receipts and are never treated as success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostDispatchResult {
    Accepted {
        elapsed_ms: u64,
    },
    Rejected {
        reason_code: SafeReasonCode,
        elapsed_ms: u64,
    },
    Timeout {
        elapsed_ms: u64,
    },
    Unknown {
        reason_code: SafeReasonCode,
        elapsed_ms: u64,
    },
}

/// Injectable host notification boundary for notifying the bound origin.
pub trait NotificationHost {
    fn notify_origin(&self, target: &HostContext, event: &NotificationEvent) -> HostDispatchResult;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedNotification {
    pub target: HostContext,
    pub event: NotificationEvent,
}

type NotifyCallback = Box<dyn Fn(&HostContext, &NotificationEvent) + Send + Sync>;

#[derive(Debug)]
struct MockHostState {
    scripted: VecDeque<HostDispatchResult>,
    fallback: HostDispatchResult,
    captured: Vec<CapturedNotification>,
}

/// Deterministic, in-process mock implementation of `NotificationHost`.
///
/// Counts invocations, captures safe events, returns scripted outcomes, and optionally
/// runs an observer callback (for testing intent-before-notify ordering or immediate wake).
pub struct MockHost {
    state: Mutex<MockHostState>,
    callback: Option<NotifyCallback>,
}

impl fmt::Debug for MockHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f.debug_struct("MockHost")
            .field("invocation_count", &guard.captured.len())
            .field("remaining_scripted", &guard.scripted.len())
            .field("has_callback", &self.callback.is_some())
            .finish()
    }
}

impl Default for MockHost {
    fn default() -> Self {
        Self::accepting()
    }
}

impl MockHost {
    pub fn accepting() -> Self {
        Self::with_result(HostDispatchResult::Accepted { elapsed_ms: 5 })
    }

    pub fn with_result(result: HostDispatchResult) -> Self {
        Self {
            state: Mutex::new(MockHostState {
                scripted: VecDeque::new(),
                fallback: result,
                captured: Vec::new(),
            }),
            callback: None,
        }
    }

    pub fn with_scripted_results(
        results: Vec<HostDispatchResult>,
        fallback: HostDispatchResult,
    ) -> Self {
        Self {
            state: Mutex::new(MockHostState {
                scripted: VecDeque::from(results),
                fallback,
                captured: Vec::new(),
            }),
            callback: None,
        }
    }

    pub fn with_callback<F>(result: HostDispatchResult, callback: F) -> Self
    where
        F: Fn(&HostContext, &NotificationEvent) + Send + Sync + 'static,
    {
        Self {
            state: Mutex::new(MockHostState {
                scripted: VecDeque::new(),
                fallback: result,
                captured: Vec::new(),
            }),
            callback: Some(Box::new(callback)),
        }
    }

    pub fn invocation_count(&self) -> usize {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.captured.len()
    }

    pub fn captured_notifications(&self) -> Vec<CapturedNotification> {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.captured.clone()
    }
}

impl NotificationHost for MockHost {
    fn notify_origin(&self, target: &HostContext, event: &NotificationEvent) -> HostDispatchResult {
        let result = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.captured.push(CapturedNotification {
                target: target.clone(),
                event: event.clone(),
            });
            guard
                .scripted
                .pop_front()
                .unwrap_or_else(|| guard.fallback.clone())
        };
        if let Some(cb) = &self.callback {
            cb(target, event);
        }
        result
    }
}
