use std::fmt::Write as _;
use std::path::Path;

use crate::protocol::{
    DeliveryOutcome, MessageId, ProtocolError, ResolutionDecision, RunId, RunState, TaskId,
    ThreadId, Timestamp, validate_version,
};
use crate::storage::{RawRunInspection, RecordSlot, inspect_run_by_id, list_all_runs};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunStatus {
    pub run_key: String,
    pub state: RunState,
    pub task_id: Option<TaskId>,
    pub origin_thread_id: Option<ThreadId>,
    pub message_id: Option<MessageId>,
    pub delivery_outcome: Option<DeliveryOutcome>,
    pub resolution_decision: Option<ResolutionDecision>,
    pub resolved_at: Option<Timestamp>,
    pub acknowledged_at: Option<Timestamp>,
    pub verify_ack_only: bool,
    pub next_action: String,
    pub issues: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingReport {
    pub entries: Vec<RunStatus>,
    pub has_inconsistent: bool,
}

impl PendingReport {
    /// Returns the number of pending entries grouped by state name.
    pub fn state_counts(&self) -> std::collections::BTreeMap<&'static str, usize> {
        let mut counts = std::collections::BTreeMap::new();
        for entry in &self.entries {
            *counts.entry(entry.state.as_str()).or_insert(0) += 1;
        }
        counts
    }

    /// Returns the total number of issues across all pending entries.
    ///
    /// Repeated issue messages are counted separately regardless of entry state or flags.
    pub fn total_issue_count(&self) -> usize {
        self.entries.iter().map(|entry| entry.issues.len()).sum()
    }

    /// Returns the number of pending entries that have at least one issue.
    ///
    /// Each entry with nonempty `issues` is counted once regardless of duplicate
    /// messages, entry state, flags, or repeated `run_key` values.
    pub fn entries_with_issues(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| !entry.issues.is_empty())
            .count()
    }
}

pub fn query_status(base_path: &Path, run_id: &RunId) -> Result<RunStatus, ProtocolError> {
    let raw = inspect_run_by_id(base_path, run_id)?;
    Ok(derive_run_status(raw))
}

pub fn query_pending(base_path: &Path) -> Result<PendingReport, ProtocolError> {
    let Some(inspections) = list_all_runs(base_path)? else {
        return Ok(PendingReport {
            entries: Vec::new(),
            has_inconsistent: false,
        });
    };

    let mut entries: Vec<RunStatus> = inspections
        .into_iter()
        .map(derive_run_status)
        .filter(|status| status.state.is_pending())
        .collect();
    entries.sort_by(|a, b| a.run_key.cmp(&b.run_key));

    let has_inconsistent = entries
        .iter()
        .any(|entry| entry.state == RunState::Inconsistent);

    Ok(PendingReport {
        entries,
        has_inconsistent,
    })
}

pub fn format_status(status: &RunStatus) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "run_id: {}", status.run_key);
    let _ = writeln!(out, "state: {}", status.state);
    if let Some(task_id) = &status.task_id {
        let _ = writeln!(out, "task_id: {task_id}");
    }
    if let Some(origin) = &status.origin_thread_id {
        let _ = writeln!(out, "origin_thread_id: {origin}");
    }
    if let Some(message_id) = &status.message_id {
        let _ = writeln!(out, "message_id: {message_id}");
    }
    if let Some(outcome) = status.delivery_outcome {
        let _ = writeln!(out, "delivery_outcome: {outcome}");
    }
    if let Some(decision) = status.resolution_decision {
        if let Some(resolved_at) = &status.resolved_at {
            let _ = writeln!(out, "resolution: {decision} (resolved_at: {resolved_at})");
        } else {
            let _ = writeln!(out, "resolution: {decision}");
        }
    }
    if let Some(ack_at) = &status.acknowledged_at {
        let _ = writeln!(
            out,
            "ack: recorded ({ack_at}; handled, does not imply accepted)"
        );
    } else if status.verify_ack_only {
        let _ = writeln!(out, "ack: pending (verify ACK only; do not re-review)");
    }
    let _ = writeln!(out, "next_action: {}", status.next_action);
    if !status.issues.is_empty() {
        let _ = writeln!(out, "issues:");
        for issue in &status.issues {
            let _ = writeln!(out, "  - {issue}");
        }
    }
    out
}

pub fn format_pending(report: &PendingReport) -> String {
    if report.entries.is_empty() {
        return "No pending runs.\n".to_string();
    }

    let mut out = String::new();
    let _ = writeln!(out, "Pending runs ({}):", report.entries.len());
    for entry in &report.entries {
        let _ = writeln!(out, "- run_id: {}", entry.run_key);
        let _ = writeln!(out, "  state: {}", entry.state);
        if let Some(task_id) = &entry.task_id {
            let _ = writeln!(out, "  task_id: {task_id}");
        }
        if let Some(origin) = &entry.origin_thread_id {
            let _ = writeln!(out, "  origin_thread_id: {origin}");
        }
        if let Some(message_id) = &entry.message_id {
            let _ = writeln!(out, "  message_id: {message_id}");
        }
        if let Some(outcome) = entry.delivery_outcome {
            let _ = writeln!(out, "  delivery_outcome: {outcome}");
        }
        if let Some(decision) = entry.resolution_decision {
            let _ = writeln!(out, "  resolution: {decision}");
        }
        if entry.verify_ack_only {
            let _ = writeln!(out, "  ack: pending (verify ACK only; do not re-review)");
        } else if let Some(ack_at) = &entry.acknowledged_at {
            let _ = writeln!(out, "  ack: recorded ({ack_at})");
        }
        let _ = writeln!(out, "  next_action: {}", entry.next_action);
        if !entry.issues.is_empty() {
            let _ = writeln!(out, "  issues:");
            for issue in &entry.issues {
                let _ = writeln!(out, "    - {issue}");
            }
        }
    }
    out
}

pub(crate) fn derive_run_status(raw: RawRunInspection) -> RunStatus {
    let mut issues = raw.directory_errors;

    let run_missing = matches!(raw.run, RecordSlot::Missing);
    let delivery_missing = matches!(raw.delivery, RecordSlot::Missing);
    let claim_missing = matches!(raw.claim, RecordSlot::Missing);
    let resolution_missing = matches!(raw.resolution, RecordSlot::Missing);

    let run = match raw.run {
        RecordSlot::Present(record) => {
            if let Some(expected_id) = &raw.valid_run_id {
                if let Err(err) = record.validate(expected_id) {
                    issues.push(format!("run.json: {err}"));
                }
            } else if let Err(err) = validate_version(record.version) {
                issues.push(format!("run.json: {err}"));
            }
            Some(record)
        }
        RecordSlot::Missing => {
            if issues.is_empty() {
                issues.push("missing required run.json".to_string());
            }
            None
        }
        RecordSlot::Error(err) => {
            issues.push(format!("run.json: {err}"));
            None
        }
    };

    let delivery = match raw.delivery {
        RecordSlot::Present(record) => {
            if let Some(r) = &run {
                if let Err(err) = record.validate_against(r) {
                    issues.push(format!("delivery.json: {err}"));
                }
            } else {
                if run_missing {
                    issues.push(
                        "out-of-order record: delivery.json exists without run.json".to_string(),
                    );
                }
                if let Err(err) = validate_version(record.version) {
                    issues.push(format!("delivery.json: {err}"));
                }
            }
            Some(record)
        }
        RecordSlot::Missing => None,
        RecordSlot::Error(err) => {
            issues.push(format!("delivery.json: {err}"));
            None
        }
    };

    let claim = match raw.claim {
        RecordSlot::Present(record) => {
            if delivery_missing {
                issues.push(
                    "out-of-order record: claim.json exists without delivery.json".to_string(),
                );
            }
            if let (Some(r), Some(d)) = (&run, &delivery) {
                if let Err(err) = record.validate_against(r, d) {
                    issues.push(format!("claim.json: {err}"));
                }
            } else if let Err(err) = validate_version(record.version) {
                issues.push(format!("claim.json: {err}"));
            }
            Some(record)
        }
        RecordSlot::Missing => None,
        RecordSlot::Error(err) => {
            issues.push(format!("claim.json: {err}"));
            None
        }
    };

    let resolution = match raw.resolution {
        RecordSlot::Present(record) => {
            if delivery_missing || claim_missing {
                issues.push(
                    "out-of-order record: resolution.json exists before delivery.json and claim.json"
                        .to_string(),
                );
            }
            if let (Some(r), Some(d), Some(c)) = (&run, &delivery, &claim) {
                if let Err(err) = record.validate_against(r, d, c) {
                    issues.push(format!("resolution.json: {err}"));
                }
            } else if let Err(err) = validate_version(record.version) {
                issues.push(format!("resolution.json: {err}"));
            }
            Some(record)
        }
        RecordSlot::Missing => None,
        RecordSlot::Error(err) => {
            issues.push(format!("resolution.json: {err}"));
            None
        }
    };

    let ack = match raw.ack {
        RecordSlot::Present(record) => {
            if delivery_missing || claim_missing || resolution_missing {
                issues.push(
                    "out-of-order record: ack.json exists before resolution.json is persisted"
                        .to_string(),
                );
            }
            if let (Some(r), Some(d), Some(c), Some(res)) = (&run, &delivery, &claim, &resolution) {
                if let Err(err) = record.validate_against(r, d, c, res) {
                    issues.push(format!("ack.json: {err}"));
                }
            } else if let Err(err) = validate_version(record.version) {
                issues.push(format!("ack.json: {err}"));
            }
            Some(record)
        }
        RecordSlot::Missing => None,
        RecordSlot::Error(err) => {
            issues.push(format!("ack.json: {err}"));
            None
        }
    };

    let task_id = run.as_ref().map(|r| r.task_id.clone());
    let origin_thread_id = run.as_ref().map(|r| r.origin_thread_id.clone());
    let message_id = delivery.as_ref().map(|d| d.message_id.clone());
    let delivery_outcome = delivery.as_ref().map(|d| d.outcome);
    let resolution_decision = resolution.as_ref().map(|res| res.decision);
    let resolved_at = resolution.as_ref().map(|res| res.resolved_at.clone());
    let acknowledged_at = ack.as_ref().map(|a| a.acknowledged_at.clone());

    let (state, verify_ack_only, next_action) = if !issues.is_empty() {
        (
            RunState::Inconsistent,
            false,
            "Inspect corrupt, mismatched, or out-of-order records manually; automatic repair is disabled."
                .to_string(),
        )
    } else {
        match (&run, &delivery, &claim, &resolution, &ack) {
            (Some(_), None, None, None, None) => (
                RunState::Created,
                false,
                "Await delivery for run.".to_string(),
            ),
            (Some(_), Some(d), None, None, None) => match d.outcome {
                DeliveryOutcome::Success => (
                    RunState::AwaitingReview,
                    false,
                    "Origin thread must claim and review the successful delivery.".to_string(),
                ),
                DeliveryOutcome::Failure => (
                    RunState::AwaitingExplanation,
                    false,
                    "Origin thread must claim and explain the failed delivery.".to_string(),
                ),
            },
            (Some(_), Some(d), Some(_), None, None) => match d.outcome {
                DeliveryOutcome::Success => (
                    RunState::ReviewClaimed,
                    false,
                    "Origin thread must persist review resolution (accepted or rejected)."
                        .to_string(),
                ),
                DeliveryOutcome::Failure => (
                    RunState::ExplanationClaimed,
                    false,
                    "Origin thread must persist failure_explained resolution.".to_string(),
                ),
            },
            (Some(_), Some(_), Some(_), Some(res), None) => (
                RunState::AckPending,
                true,
                format!(
                    "Resolution '{}' is already persisted; verify and record ACK only (do not re-review).",
                    res.decision
                ),
            ),
            (Some(_), Some(_), Some(_), Some(_), Some(_)) => (
                RunState::Completed,
                false,
                "Run is completed; ACK confirms handled (does not imply accepted).".to_string(),
            ),
            _ => {
                issues.push("unexpected combination of protocol records".to_string());
                (
                    RunState::Inconsistent,
                    false,
                    "Inspect corrupt, mismatched, or out-of-order records manually; automatic repair is disabled."
                        .to_string(),
                )
            }
        }
    };

    RunStatus {
        run_key: raw.run_key,
        state,
        task_id,
        origin_thread_id,
        message_id,
        delivery_outcome,
        resolution_decision,
        resolved_at,
        acknowledged_at,
        verify_ack_only,
        next_action,
        issues,
    }
}
