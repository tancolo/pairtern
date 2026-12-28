use std::fmt;

use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u32 = 1;

const MAX_ID_LEN: usize = 128;
const MAX_DIGEST_LEN: usize = 256;
const MAX_TEXT_LEN: usize = 1024;

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "con", "prn", "aux", "nul", "clock$", "conin$", "conout$", "com0", "com1", "com2", "com3",
    "com4", "com5", "com6", "com7", "com8", "com9", "lpt0", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5",
    "lpt6", "lpt7", "lpt8", "lpt9",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    InvalidIdentifier {
        field: &'static str,
        reason: String,
    },
    InvalidField {
        field: &'static str,
        reason: String,
    },
    UnsupportedVersion {
        expected: u32,
        found: u32,
    },
    UnsafePath {
        path: String,
        reason: String,
    },
    RunAlreadyExists {
        run_id: String,
    },
    RunNotFound {
        run_id: String,
    },
    BindingMismatch {
        field: &'static str,
        expected: String,
        actual: String,
    },
    WrongOriginThread {
        expected: String,
        actual: String,
    },
    InvalidOrder {
        message: String,
    },
    SecondLogicalDelivery {
        run_id: String,
        existing_message_id: String,
        incoming_message_id: String,
    },
    ConflictingDuplicateDelivery {
        run_id: String,
        message_id: String,
        reason: String,
    },
    AlreadyClaimed {
        run_id: String,
        message_id: String,
    },
    InvalidDecisionForOutcome {
        outcome: DeliveryOutcome,
        decision: ResolutionDecision,
    },
    AlreadyResolved {
        run_id: String,
        message_id: String,
    },
    AlreadyAcknowledged {
        run_id: String,
        message_id: String,
    },
    CorruptRecord {
        file: String,
        reason: String,
    },
    InconsistentRun {
        run_id: String,
        reasons: Vec<String>,
    },
    Io {
        operation: &'static str,
        message: String,
    },
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidIdentifier { field, reason } => {
                write!(f, "invalid identifier '{field}': {reason}")
            }
            Self::InvalidField { field, reason } => {
                write!(f, "invalid field '{field}': {reason}")
            }
            Self::UnsupportedVersion { expected, found } => {
                write!(
                    f,
                    "unsupported protocol version {found} (expected {expected})"
                )
            }
            Self::UnsafePath { path, reason } => {
                write!(f, "unsafe path '{path}': {reason}")
            }
            Self::RunAlreadyExists { run_id } => {
                write!(f, "run '{run_id}' already exists")
            }
            Self::RunNotFound { run_id } => {
                write!(f, "run '{run_id}' not found")
            }
            Self::BindingMismatch {
                field,
                expected,
                actual,
            } => {
                write!(
                    f,
                    "binding mismatch for '{field}': expected '{expected}', got '{actual}'"
                )
            }
            Self::WrongOriginThread { expected, actual } => {
                write!(
                    f,
                    "origin thread mismatch: expected '{expected}', got '{actual}'"
                )
            }
            Self::InvalidOrder { message } => {
                write!(f, "invalid protocol order: {message}")
            }
            Self::SecondLogicalDelivery {
                run_id,
                existing_message_id,
                incoming_message_id,
            } => {
                write!(
                    f,
                    "run '{run_id}' already has logical delivery '{existing_message_id}'; rejected second delivery '{incoming_message_id}'"
                )
            }
            Self::ConflictingDuplicateDelivery {
                run_id,
                message_id,
                reason,
            } => {
                write!(
                    f,
                    "conflicting duplicate delivery for run '{run_id}', message '{message_id}': {reason}"
                )
            }
            Self::AlreadyClaimed { run_id, message_id } => {
                write!(
                    f,
                    "delivery '{message_id}' for run '{run_id}' has already been claimed"
                )
            }
            Self::InvalidDecisionForOutcome { outcome, decision } => {
                write!(
                    f,
                    "resolution decision '{decision}' is not valid for delivery outcome '{outcome}'"
                )
            }
            Self::AlreadyResolved { run_id, message_id } => {
                write!(
                    f,
                    "delivery '{message_id}' for run '{run_id}' has already been resolved"
                )
            }
            Self::AlreadyAcknowledged { run_id, message_id } => {
                write!(
                    f,
                    "delivery '{message_id}' for run '{run_id}' has already been acknowledged"
                )
            }
            Self::CorruptRecord { file, reason } => {
                write!(f, "corrupt record '{file}': {reason}")
            }
            Self::InconsistentRun { run_id, reasons } => {
                write!(f, "run '{run_id}' is inconsistent: {}", reasons.join("; "))
            }
            Self::Io { operation, message } => {
                write!(f, "I/O error during {operation}: {message}")
            }
        }
    }
}

impl std::error::Error for ProtocolError {}

macro_rules! validated_string_type {
    ($name:ident, $validator:ident) => {
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Result<Self, ProtocolError> {
                let s = value.into();
                $validator(&s)?;
                Ok(Self(s))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = ProtocolError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

validated_string_type!(RunId, validate_run_id);
validated_string_type!(TaskId, validate_task_id);
validated_string_type!(ThreadId, validate_thread_id);
validated_string_type!(MessageId, validate_message_id);
validated_string_type!(Digest, validate_digest);
validated_string_type!(Timestamp, validate_timestamp);
validated_string_type!(NonEmptyText, validate_non_empty_text);

pub fn validate_run_id(value: &str) -> Result<(), ProtocolError> {
    if value.is_empty() {
        return Err(ProtocolError::InvalidIdentifier {
            field: "run_id",
            reason: "must not be empty".to_string(),
        });
    }
    if value.len() > MAX_ID_LEN {
        return Err(ProtocolError::InvalidIdentifier {
            field: "run_id",
            reason: format!("exceeds maximum length of {MAX_ID_LEN} bytes"),
        });
    }
    if value == "." || value == ".." || value.contains("..") {
        return Err(ProtocolError::InvalidIdentifier {
            field: "run_id",
            reason: "path traversal segments are forbidden".to_string(),
        });
    }
    if value.ends_with('.') || value.ends_with(' ') {
        return Err(ProtocolError::InvalidIdentifier {
            field: "run_id",
            reason: "trailing dots and spaces are forbidden on Windows".to_string(),
        });
    }
    if value.contains('/') || value.contains('\\') {
        return Err(ProtocolError::InvalidIdentifier {
            field: "run_id",
            reason: "path separators are forbidden".to_string(),
        });
    }
    if value.contains(':') {
        return Err(ProtocolError::InvalidIdentifier {
            field: "run_id",
            reason: "drive prefixes and alternate data streams (':') are forbidden".to_string(),
        });
    }
    if value.bytes().any(|b| b.is_ascii_uppercase()) {
        return Err(ProtocolError::InvalidIdentifier {
            field: "run_id",
            reason: "uppercase characters are forbidden to prevent Windows case aliases"
                .to_string(),
        });
    }
    let bytes = value.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return Err(ProtocolError::InvalidIdentifier {
            field: "run_id",
            reason: "must start with a lowercase ASCII letter or digit".to_string(),
        });
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(ProtocolError::InvalidIdentifier {
            field: "run_id",
            reason: "only lowercase ASCII letters, digits, '-', '_', and '.' are allowed"
                .to_string(),
        });
    }
    let stem = value.split('.').next().unwrap_or(value);
    if WINDOWS_RESERVED_NAMES.contains(&stem) {
        return Err(ProtocolError::InvalidIdentifier {
            field: "run_id",
            reason: format!("'{value}' uses a Windows reserved device name"),
        });
    }
    Ok(())
}

fn validate_generic_id(field: &'static str, value: &str) -> Result<(), ProtocolError> {
    if value.is_empty() {
        return Err(ProtocolError::InvalidIdentifier {
            field,
            reason: "must not be empty".to_string(),
        });
    }
    if value.len() > MAX_ID_LEN {
        return Err(ProtocolError::InvalidIdentifier {
            field,
            reason: format!("exceeds maximum length of {MAX_ID_LEN} bytes"),
        });
    }
    if value.contains("..") {
        return Err(ProtocolError::InvalidIdentifier {
            field,
            reason: "must not contain '..'".to_string(),
        });
    }
    if value.ends_with('.') || value.ends_with(' ') {
        return Err(ProtocolError::InvalidIdentifier {
            field,
            reason: "must not end with '.' or space".to_string(),
        });
    }
    let bytes = value.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(ProtocolError::InvalidIdentifier {
            field,
            reason: "must start with an ASCII letter or digit".to_string(),
        });
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(ProtocolError::InvalidIdentifier {
            field,
            reason: "only ASCII letters, digits, '-', '_', and '.' are allowed".to_string(),
        });
    }
    Ok(())
}

fn validate_task_id(value: &str) -> Result<(), ProtocolError> {
    validate_generic_id("task_id", value)
}

fn validate_thread_id(value: &str) -> Result<(), ProtocolError> {
    validate_generic_id("origin_thread_id", value)
}

fn validate_message_id(value: &str) -> Result<(), ProtocolError> {
    validate_generic_id("message_id", value)
}

fn validate_digest(value: &str) -> Result<(), ProtocolError> {
    if value.is_empty() {
        return Err(ProtocolError::InvalidField {
            field: "digest",
            reason: "must not be empty".to_string(),
        });
    }
    if value.len() > MAX_DIGEST_LEN {
        return Err(ProtocolError::InvalidField {
            field: "digest",
            reason: format!("exceeds maximum length of {MAX_DIGEST_LEN} bytes"),
        });
    }
    if !value.bytes().all(|b| (0x21..=0x7E).contains(&b)) {
        return Err(ProtocolError::InvalidField {
            field: "digest",
            reason: "must contain only printable non-whitespace ASCII characters".to_string(),
        });
    }
    Ok(())
}

fn validate_non_empty_text(value: &str) -> Result<(), ProtocolError> {
    if value.trim().is_empty() {
        return Err(ProtocolError::InvalidField {
            field: "text",
            reason: "must not be empty or whitespace-only".to_string(),
        });
    }
    if value.len() > MAX_TEXT_LEN {
        return Err(ProtocolError::InvalidField {
            field: "text",
            reason: format!("exceeds maximum length of {MAX_TEXT_LEN} bytes"),
        });
    }
    if value.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(ProtocolError::InvalidField {
            field: "text",
            reason: "control characters are forbidden".to_string(),
        });
    }
    Ok(())
}

fn validate_timestamp(value: &str) -> Result<(), ProtocolError> {
    let invalid = || ProtocolError::InvalidField {
        field: "timestamp",
        reason: "must be a valid RFC 3339 timestamp (e.g. 2026-04-01T12:00:00Z)".to_string(),
    };

    let bytes = value.as_bytes();
    if bytes.len() < 20 || bytes.len() > 64 {
        return Err(invalid());
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return Err(invalid());
    }

    let year = parse_u32_digits(&bytes[0..4]).ok_or_else(invalid)?;
    let month = parse_u32_digits(&bytes[5..7]).ok_or_else(invalid)?;
    let day = parse_u32_digits(&bytes[8..10]).ok_or_else(invalid)?;
    let hour = parse_u32_digits(&bytes[11..13]).ok_or_else(invalid)?;
    let minute = parse_u32_digits(&bytes[14..16]).ok_or_else(invalid)?;
    let second = parse_u32_digits(&bytes[17..19]).ok_or_else(invalid)?;

    if !(1..=12).contains(&month) {
        return Err(invalid());
    }
    let max_day = days_in_month(year, month);
    if !(1..=max_day).contains(&day) {
        return Err(invalid());
    }
    if hour > 23 || minute > 59 || second > 60 {
        return Err(invalid());
    }

    let mut idx = 19;
    if idx < bytes.len() && bytes[idx] == b'.' {
        idx += 1;
        let frac_start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            idx += 1;
        }
        let frac_len = idx - frac_start;
        if frac_len == 0 || frac_len > 9 {
            return Err(invalid());
        }
    }

    if idx >= bytes.len() {
        return Err(invalid());
    }
    match bytes[idx] {
        b'Z' => {
            if idx + 1 != bytes.len() {
                return Err(invalid());
            }
        }
        b'+' | b'-' => {
            if idx + 6 != bytes.len() || bytes[idx + 3] != b':' {
                return Err(invalid());
            }
            let tz_hour = parse_u32_digits(&bytes[idx + 1..idx + 3]).ok_or_else(invalid)?;
            let tz_min = parse_u32_digits(&bytes[idx + 4..idx + 6]).ok_or_else(invalid)?;
            if tz_hour > 23 || tz_min > 59 {
                return Err(invalid());
            }
        }
        _ => return Err(invalid()),
    }

    Ok(())
}

fn parse_u32_digits(slice: &[u8]) -> Option<u32> {
    if slice.is_empty() || !slice.iter().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut acc = 0u32;
    for &b in slice {
        acc = acc * 10 + u32::from(b - b'0');
    }
    Some(acc)
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryOutcome {
    Success,
    Failure,
}

impl DeliveryOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failure => "failure",
        }
    }
}

impl fmt::Display for DeliveryOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionDecision {
    Accepted,
    Rejected,
    FailureExplained,
}

impl ResolutionDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
            Self::FailureExplained => "failure_explained",
        }
    }

    pub fn is_valid_for_outcome(self, outcome: DeliveryOutcome) -> bool {
        match outcome {
            DeliveryOutcome::Success => matches!(self, Self::Accepted | Self::Rejected),
            DeliveryOutcome::Failure => matches!(self, Self::FailureExplained),
        }
    }
}

impl fmt::Display for ResolutionDecision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Created,
    AwaitingReview,
    ReviewClaimed,
    AwaitingExplanation,
    ExplanationClaimed,
    AckPending,
    Completed,
    Inconsistent,
}

impl RunState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::AwaitingReview => "awaiting_review",
            Self::ReviewClaimed => "review_claimed",
            Self::AwaitingExplanation => "awaiting_explanation",
            Self::ExplanationClaimed => "explanation_claimed",
            Self::AckPending => "ack_pending",
            Self::Completed => "completed",
            Self::Inconsistent => "inconsistent",
        }
    }

    pub fn is_pending(self) -> bool {
        !matches!(self, Self::Completed)
    }
}

impl fmt::Display for RunState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunRecord {
    pub version: u32,
    pub run_id: RunId,
    pub task_id: TaskId,
    pub origin_thread_id: ThreadId,
    pub input_digest: Digest,
    pub created_at: Timestamp,
}

impl RunRecord {
    pub fn validate(&self, expected_run_id: &RunId) -> Result<(), ProtocolError> {
        validate_version(self.version)?;
        if &self.run_id != expected_run_id {
            return Err(ProtocolError::BindingMismatch {
                field: "run_id",
                expected: expected_run_id.to_string(),
                actual: self.run_id.to_string(),
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryRecord {
    pub version: u32,
    pub run_id: RunId,
    pub task_id: TaskId,
    pub origin_thread_id: ThreadId,
    pub input_digest: Digest,
    pub message_id: MessageId,
    pub outcome: DeliveryOutcome,
    pub payload_digest: Digest,
    pub delivered_at: Timestamp,
}

impl DeliveryRecord {
    pub fn validate_against(&self, run: &RunRecord) -> Result<(), ProtocolError> {
        validate_version(self.version)?;
        check_eq("run_id", run.run_id.as_str(), self.run_id.as_str())?;
        check_eq("task_id", run.task_id.as_str(), self.task_id.as_str())?;
        check_origin(
            run.origin_thread_id.as_str(),
            self.origin_thread_id.as_str(),
        )?;
        check_eq(
            "input_digest",
            run.input_digest.as_str(),
            self.input_digest.as_str(),
        )?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimRecord {
    pub version: u32,
    pub run_id: RunId,
    pub task_id: TaskId,
    pub origin_thread_id: ThreadId,
    pub message_id: MessageId,
    pub delivery_outcome: DeliveryOutcome,
    pub payload_digest: Digest,
    pub claimed_at: Timestamp,
}

impl ClaimRecord {
    pub fn validate_against(
        &self,
        run: &RunRecord,
        delivery: &DeliveryRecord,
    ) -> Result<(), ProtocolError> {
        validate_version(self.version)?;
        check_eq("run_id", run.run_id.as_str(), self.run_id.as_str())?;
        check_eq("task_id", run.task_id.as_str(), self.task_id.as_str())?;
        check_origin(
            run.origin_thread_id.as_str(),
            self.origin_thread_id.as_str(),
        )?;
        check_eq(
            "message_id",
            delivery.message_id.as_str(),
            self.message_id.as_str(),
        )?;
        if self.delivery_outcome != delivery.outcome {
            return Err(ProtocolError::BindingMismatch {
                field: "delivery_outcome",
                expected: delivery.outcome.to_string(),
                actual: self.delivery_outcome.to_string(),
            });
        }
        check_eq(
            "payload_digest",
            delivery.payload_digest.as_str(),
            self.payload_digest.as_str(),
        )?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolutionRecord {
    pub version: u32,
    pub run_id: RunId,
    pub task_id: TaskId,
    pub origin_thread_id: ThreadId,
    pub message_id: MessageId,
    pub delivery_outcome: DeliveryOutcome,
    pub payload_digest: Digest,
    pub decision: ResolutionDecision,
    pub reason: NonEmptyText,
    pub evidence: NonEmptyText,
    pub resolved_at: Timestamp,
}

impl ResolutionRecord {
    pub fn validate_against(
        &self,
        run: &RunRecord,
        delivery: &DeliveryRecord,
        claim: &ClaimRecord,
    ) -> Result<(), ProtocolError> {
        validate_version(self.version)?;
        check_eq("run_id", run.run_id.as_str(), self.run_id.as_str())?;
        check_eq("task_id", run.task_id.as_str(), self.task_id.as_str())?;
        check_origin(
            run.origin_thread_id.as_str(),
            self.origin_thread_id.as_str(),
        )?;
        check_origin(
            claim.origin_thread_id.as_str(),
            self.origin_thread_id.as_str(),
        )?;
        check_eq(
            "message_id",
            delivery.message_id.as_str(),
            self.message_id.as_str(),
        )?;
        check_eq(
            "message_id",
            claim.message_id.as_str(),
            self.message_id.as_str(),
        )?;
        if self.delivery_outcome != delivery.outcome {
            return Err(ProtocolError::BindingMismatch {
                field: "delivery_outcome",
                expected: delivery.outcome.to_string(),
                actual: self.delivery_outcome.to_string(),
            });
        }
        if self.delivery_outcome != claim.delivery_outcome {
            return Err(ProtocolError::BindingMismatch {
                field: "delivery_outcome",
                expected: claim.delivery_outcome.to_string(),
                actual: self.delivery_outcome.to_string(),
            });
        }
        check_eq(
            "payload_digest",
            delivery.payload_digest.as_str(),
            self.payload_digest.as_str(),
        )?;
        check_eq(
            "payload_digest",
            claim.payload_digest.as_str(),
            self.payload_digest.as_str(),
        )?;
        if !self.decision.is_valid_for_outcome(delivery.outcome) {
            return Err(ProtocolError::InvalidDecisionForOutcome {
                outcome: delivery.outcome,
                decision: self.decision,
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AckRecord {
    pub version: u32,
    pub run_id: RunId,
    pub task_id: TaskId,
    pub origin_thread_id: ThreadId,
    pub message_id: MessageId,
    pub payload_digest: Digest,
    pub resolution_decision: ResolutionDecision,
    pub resolved_at: Timestamp,
    pub acknowledged_at: Timestamp,
}

impl AckRecord {
    pub fn validate_against(
        &self,
        run: &RunRecord,
        delivery: &DeliveryRecord,
        claim: &ClaimRecord,
        resolution: &ResolutionRecord,
    ) -> Result<(), ProtocolError> {
        validate_version(self.version)?;
        check_eq("run_id", run.run_id.as_str(), self.run_id.as_str())?;
        check_eq("task_id", run.task_id.as_str(), self.task_id.as_str())?;
        check_origin(
            run.origin_thread_id.as_str(),
            self.origin_thread_id.as_str(),
        )?;
        check_origin(
            claim.origin_thread_id.as_str(),
            self.origin_thread_id.as_str(),
        )?;
        check_origin(
            resolution.origin_thread_id.as_str(),
            self.origin_thread_id.as_str(),
        )?;
        check_eq(
            "message_id",
            delivery.message_id.as_str(),
            self.message_id.as_str(),
        )?;
        check_eq(
            "message_id",
            claim.message_id.as_str(),
            self.message_id.as_str(),
        )?;
        check_eq(
            "message_id",
            resolution.message_id.as_str(),
            self.message_id.as_str(),
        )?;
        check_eq(
            "payload_digest",
            delivery.payload_digest.as_str(),
            self.payload_digest.as_str(),
        )?;
        check_eq(
            "payload_digest",
            resolution.payload_digest.as_str(),
            self.payload_digest.as_str(),
        )?;
        if self.resolution_decision != resolution.decision {
            return Err(ProtocolError::BindingMismatch {
                field: "resolution_decision",
                expected: resolution.decision.to_string(),
                actual: self.resolution_decision.to_string(),
            });
        }
        check_eq(
            "resolved_at",
            resolution.resolved_at.as_str(),
            self.resolved_at.as_str(),
        )?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateRunInput {
    pub run_id: RunId,
    pub task_id: TaskId,
    pub origin_thread_id: ThreadId,
    pub input_digest: Digest,
    pub created_at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordDeliveryInput {
    pub run_id: RunId,
    pub task_id: TaskId,
    pub origin_thread_id: ThreadId,
    pub input_digest: Digest,
    pub message_id: MessageId,
    pub outcome: DeliveryOutcome,
    pub payload_digest: Digest,
    pub delivered_at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimDeliveryInput {
    pub run_id: RunId,
    pub task_id: TaskId,
    pub origin_thread_id: ThreadId,
    pub message_id: MessageId,
    pub delivery_outcome: DeliveryOutcome,
    pub payload_digest: Digest,
    pub claimed_at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordResolutionInput {
    pub run_id: RunId,
    pub task_id: TaskId,
    pub origin_thread_id: ThreadId,
    pub message_id: MessageId,
    pub delivery_outcome: DeliveryOutcome,
    pub payload_digest: Digest,
    pub decision: ResolutionDecision,
    pub reason: NonEmptyText,
    pub evidence: NonEmptyText,
    pub resolved_at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordAckInput {
    pub run_id: RunId,
    pub task_id: TaskId,
    pub origin_thread_id: ThreadId,
    pub message_id: MessageId,
    pub payload_digest: Digest,
    pub resolution_decision: ResolutionDecision,
    pub resolved_at: Timestamp,
    pub acknowledged_at: Timestamp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryStatus {
    Recorded,
    DuplicateIdempotent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryReceipt {
    pub record: DeliveryRecord,
    pub status: DeliveryStatus,
}

pub fn validate_version(version: u32) -> Result<(), ProtocolError> {
    if version != PROTOCOL_VERSION {
        return Err(ProtocolError::UnsupportedVersion {
            expected: PROTOCOL_VERSION,
            found: version,
        });
    }
    Ok(())
}

fn check_eq(field: &'static str, expected: &str, actual: &str) -> Result<(), ProtocolError> {
    if expected != actual {
        return Err(ProtocolError::BindingMismatch {
            field,
            expected: expected.to_string(),
            actual: actual.to_string(),
        });
    }
    Ok(())
}

fn check_origin(expected: &str, actual: &str) -> Result<(), ProtocolError> {
    if expected != actual {
        return Err(ProtocolError::WrongOriginThread {
            expected: expected.to_string(),
            actual: actual.to_string(),
        });
    }
    Ok(())
}
