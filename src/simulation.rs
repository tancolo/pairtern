use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::protocol::{
    DeliveryOutcome, Digest, MessageId, NonEmptyText, PROTOCOL_VERSION, ProtocolError,
    ResolutionDecision, RunId, TaskId, ThreadId, Timestamp, validate_version,
};

pub const SIMULATED_TASK_ID: &str = "task-gregorian-leap-year-v1";
pub const SIMULATED_ORIGIN_THREAD_ID: &str = "sim-origin-thread-1";
pub const SIMULATED_MESSAGE_ID: &str = "msg-final-1";

pub const ARTIFACTS_DIR_NAME: &str = "artifacts";
pub const ARTIFACT_FILE: &str = "result.json";

pub const REQUIRED_LEAP_YEAR_CASES: [(u32, bool); 5] = [
    (2023, false),
    (2024, true),
    (1900, false),
    (2000, true),
    (2100, false),
];

pub const CENTURY_LEAP_YEAR_CASES: [u32; 3] = [1900, 2000, 2100];

pub const FIXED_TASK_SPEC_JSON: &str = r#"{"task_id":"task-gregorian-leap-year-v1","rule":"gregorian_leap_year","required_years":[2023,2024,1900,2000,2100],"required_test_coverage":"all_required_years_including_century_cases"}"#;

const MAX_PROTOCOL_TEXT_BYTES: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SimulationScenario {
    Correct,
    Flawed,
    Failure,
}

impl SimulationScenario {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Correct => "correct",
            Self::Flawed => "flawed",
            Self::Failure => "failure",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "correct" => Some(Self::Correct),
            "flawed" => Some(Self::Flawed),
            "failure" => Some(Self::Failure),
            _ => None,
        }
    }
}

impl fmt::Display for SimulationScenario {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopAfter {
    Delivery,
    Claim,
    Resolution,
}

impl StopAfter {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Delivery => "delivery",
            Self::Claim => "claim",
            Self::Resolution => "resolution",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "delivery" => Some(Self::Delivery),
            "claim" => Some(Self::Claim),
            "resolution" => Some(Self::Resolution),
            _ => None,
        }
    }
}

impl fmt::Display for StopAfter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct YearEvaluation {
    pub year: u32,
    pub is_leap: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuccessCandidate {
    pub implementation_summary: String,
    pub self_reported_passed: bool,
    pub computed_results: Vec<YearEvaluation>,
    pub tested_years: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailureDetail {
    pub stage: String,
    pub error_code: String,
    pub summary: String,
    pub diagnostic: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ArtifactPayload {
    Development(crate::development::Submission),
    SuccessCandidate(SuccessCandidate),
    ExecutionFailure(FailureDetail),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryArtifact {
    pub version: u32,
    pub run_id: RunId,
    pub task_id: TaskId,
    pub origin_thread_id: ThreadId,
    pub message_id: MessageId,
    pub input_digest: Digest,
    pub outcome: DeliveryOutcome,
    pub scenario_label: String,
    pub produced_at: Timestamp,
    pub payload: ArtifactPayload,
}

impl DeliveryArtifact {
    pub fn validate_structure(&self) -> Result<(), String> {
        if let Err(err) = validate_version(self.version) {
            return Err(err.to_string());
        }
        if !is_valid_sha256_digest(&self.input_digest) {
            return Err("input_digest must use lowercase sha256:<64-hex> format".to_string());
        }
        if self.scenario_label.trim().is_empty()
            || self.scenario_label.bytes().any(|b| b < 0x20 || b == 0x7F)
        {
            return Err(
                "scenario_label must be non-empty and free of control characters".to_string(),
            );
        }
        if self.task_id.as_str() == crate::development::TASK {
            return match &self.payload {
                ArtifactPayload::Development(submission) => submission.validate(self),
                _ => Err("development payload required".into()),
            };
        }
        match (self.outcome, &self.payload) {
            (_, ArtifactPayload::Development(_)) => Err("unexpected development payload".into()),
            (DeliveryOutcome::Success, ArtifactPayload::SuccessCandidate(candidate)) => {
                if candidate.implementation_summary.trim().is_empty() {
                    return Err(
                        "success candidate implementation_summary must not be empty".to_string()
                    );
                }
                Ok(())
            }
            (DeliveryOutcome::Failure, ArtifactPayload::ExecutionFailure(failure)) => {
                if failure.stage.trim().is_empty()
                    || failure.error_code.trim().is_empty()
                    || failure.summary.trim().is_empty()
                    || failure.diagnostic.trim().is_empty()
                {
                    return Err("execution failure detail fields must all be non-empty".to_string());
                }
                Ok(())
            }
            (DeliveryOutcome::Success, ArtifactPayload::ExecutionFailure(_)) => Err(
                "artifact outcome 'success' conflicts with execution_failure payload".to_string(),
            ),
            (DeliveryOutcome::Failure, ArtifactPayload::SuccessCandidate(_)) => Err(
                "artifact outcome 'failure' conflicts with success_candidate payload".to_string(),
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewVerdict {
    pub decision: ResolutionDecision,
    pub reason: NonEmptyText,
    pub evidence: NonEmptyText,
    pub findings: Vec<String>,
}

pub fn compute_sha256_digest(bytes: &[u8]) -> Digest {
    let hash = Sha256::digest(bytes);
    let mut encoded = String::with_capacity(7 + 64);
    encoded.push_str("sha256:");
    for byte in hash {
        encoded.push(hex_nibble(byte >> 4));
        encoded.push(hex_nibble(byte & 0x0F));
    }
    Digest::new(encoded).expect("sha256 lowercase hex digest is always a valid protocol Digest")
}

pub fn fixed_task_input_digest() -> Digest {
    compute_sha256_digest(FIXED_TASK_SPEC_JSON.as_bytes())
}

pub fn is_valid_sha256_digest(digest: &Digest) -> bool {
    let Some(hex) = digest.as_str().strip_prefix("sha256:") else {
        return false;
    };
    hex.len() == 64
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn is_gregorian_leap_year(year: u32) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

fn flawed_divisible_by_4_leap_year(year: u32) -> bool {
    year.is_multiple_of(4)
}

pub fn execute_simulated_task(
    scenario: SimulationScenario,
    run_id: &RunId,
    task_id: &TaskId,
    origin_thread_id: &ThreadId,
    message_id: &MessageId,
    input_digest: &Digest,
    produced_at: Timestamp,
) -> DeliveryArtifact {
    let (outcome, payload) = match scenario {
        SimulationScenario::Correct => {
            let computed_results = REQUIRED_LEAP_YEAR_CASES
                .iter()
                .map(|&(year, _)| YearEvaluation {
                    year,
                    is_leap: is_gregorian_leap_year(year),
                })
                .collect();
            let tested_years = REQUIRED_LEAP_YEAR_CASES
                .iter()
                .map(|&(year, _)| year)
                .collect();
            (
                DeliveryOutcome::Success,
                ArtifactPayload::SuccessCandidate(SuccessCandidate {
                    implementation_summary: "Simulated Gregorian leap year function (divisible by 4, excluding multiples of 100 unless divisible by 400) with full test coverage.".to_string(),
                    self_reported_passed: true,
                    computed_results,
                    tested_years,
                }),
            )
        }
        SimulationScenario::Flawed => {
            let computed_results = REQUIRED_LEAP_YEAR_CASES
                .iter()
                .map(|&(year, _)| YearEvaluation {
                    year,
                    is_leap: flawed_divisible_by_4_leap_year(year),
                })
                .collect();
            (
                DeliveryOutcome::Success,
                ArtifactPayload::SuccessCandidate(SuccessCandidate {
                    implementation_summary: "Simulated leap year function checking divisibility by 4 only, tested against 2023 and 2024.".to_string(),
                    self_reported_passed: true,
                    computed_results,
                    tested_years: vec![2023, 2024],
                }),
            )
        }
        SimulationScenario::Failure => (
            DeliveryOutcome::Failure,
            ArtifactPayload::ExecutionFailure(FailureDetail {
                stage: "compile".to_string(),
                error_code: "E0308".to_string(),
                summary: "simulated compilation failed in is_leap_year: mismatched return type"
                    .to_string(),
                diagnostic: "expected bool, found integer in simulated candidate implementation; no deliverable candidate produced".to_string(),
            }),
        ),
    };

    DeliveryArtifact {
        version: PROTOCOL_VERSION,
        run_id: run_id.clone(),
        task_id: task_id.clone(),
        origin_thread_id: origin_thread_id.clone(),
        message_id: message_id.clone(),
        input_digest: input_digest.clone(),
        outcome,
        scenario_label: scenario.as_str().to_string(),
        produced_at,
        payload,
    }
}

pub fn evaluate_persisted_artifact(
    artifact: &DeliveryArtifact,
    artifact_digest: &Digest,
) -> Result<ReviewVerdict, ProtocolError> {
    if let Err(reason) = artifact.validate_structure() {
        return Err(ProtocolError::CorruptRecord {
            file: ARTIFACT_FILE.to_string(),
            reason,
        });
    }
    match (artifact.outcome, &artifact.payload) {
        (DeliveryOutcome::Success, ArtifactPayload::SuccessCandidate(candidate)) => {
            review_success_candidate(candidate)
        }
        (DeliveryOutcome::Failure, ArtifactPayload::ExecutionFailure(failure)) => {
            explain_execution_failure(failure, artifact_digest)
        }
        _ => Err(ProtocolError::CorruptRecord {
            file: ARTIFACT_FILE.to_string(),
            reason: "artifact outcome does not match payload kind".to_string(),
        }),
    }
}

pub fn review_success_candidate(
    candidate: &SuccessCandidate,
) -> Result<ReviewVerdict, ProtocolError> {
    // Deliberately ignore `candidate.self_reported_passed` and any external scenario labels,
    // run IDs, or digests. Decisions are derived solely from computed results and tested years.
    let mut findings = Vec::new();
    let mut computed_map: BTreeMap<u32, bool> = BTreeMap::new();
    let mut mismatches = Vec::new();

    for entry in &candidate.computed_results {
        if entry.year == 0 {
            findings.push("invalid year 0 in computed_results".to_string());
            continue;
        }
        if let Some(&existing) = computed_map.get(&entry.year) {
            if existing != entry.is_leap {
                findings.push(format!(
                    "conflicting duplicate computed result for year {}: {} vs {}",
                    entry.year, existing, entry.is_leap
                ));
            } else {
                findings.push(format!("duplicate computed result for year {}", entry.year));
            }
        } else {
            computed_map.insert(entry.year, entry.is_leap);
        }
    }

    let required_set: BTreeSet<u32> = REQUIRED_LEAP_YEAR_CASES.iter().map(|&(y, _)| y).collect();

    for &(year, expected) in &REQUIRED_LEAP_YEAR_CASES {
        match computed_map.get(&year) {
            None => {
                findings.push(format!(
                    "missing required computed result for year {year} (expected {expected})"
                ));
            }
            Some(&actual) if actual != expected => {
                let detail = format!("year {year} expected {expected} actual {actual}");
                mismatches.push(detail.clone());
                findings.push(detail);
            }
            Some(_) => {}
        }
    }

    for (&year, &actual) in &computed_map {
        if !required_set.contains(&year) {
            let expected = is_gregorian_leap_year(year);
            if actual != expected {
                let detail = format!(
                    "extra conflicting computed result for year {year}: expected {expected} actual {actual}"
                );
                mismatches.push(detail.clone());
                findings.push(detail);
            }
        }
    }

    let mut tested_set: BTreeSet<u32> = BTreeSet::new();
    for &year in &candidate.tested_years {
        if year == 0 {
            findings.push("invalid year 0 in tested_years".to_string());
            continue;
        }
        if !tested_set.insert(year) {
            findings.push(format!("duplicate tested year {year}"));
            continue;
        }
        if !computed_map.contains_key(&year) {
            findings.push(format!(
                "extra conflicting tested year {year} has no matching computed result"
            ));
        }
    }

    let mut missing_tested = Vec::new();
    for &(year, _) in &REQUIRED_LEAP_YEAR_CASES {
        if !tested_set.contains(&year) {
            missing_tested.push(year);
        }
    }
    if !missing_tested.is_empty() {
        findings.push(format!(
            "untested required years: {}",
            format_u32_list(&missing_tested)
        ));
    }

    let mut missing_century = Vec::new();
    for year in CENTURY_LEAP_YEAR_CASES {
        if !tested_set.contains(&year) {
            missing_century.push(year);
        }
    }
    if !missing_century.is_empty() {
        findings.push(format!(
            "century rule untested for years: {}",
            format_u32_list(&missing_century)
        ));
    }

    if findings.is_empty() {
        let verified_pairs: Vec<String> = REQUIRED_LEAP_YEAR_CASES
            .iter()
            .map(|&(y, exp)| format!("{y}:{exp}"))
            .collect();
        let tested_sorted: Vec<u32> = tested_set.into_iter().collect();
        let reason = make_protocol_text(
            "Accepted by independent rule-based reviewer: all required Gregorian leap year results and century-rule test coverage checks passed.",
        )?;
        let evidence = make_protocol_text(&format!(
            "criteria=gregorian_leap_year_v1; verified_results=[{}]; tested_years={}; century_rule_coverage=complete",
            verified_pairs.join(", "),
            format_u32_list(&tested_sorted),
        ))?;
        Ok(ReviewVerdict {
            decision: ResolutionDecision::Accepted,
            reason,
            evidence,
            findings,
        })
    } else {
        let mut reason_parts = Vec::new();
        if !mismatches.is_empty() {
            reason_parts.push(format!(
                "{} result mismatch(es) ({})",
                mismatches.len(),
                mismatches.join("; ")
            ));
        }
        if !missing_century.is_empty() {
            reason_parts.push(format!(
                "century rule untested for years {}",
                format_u32_list(&missing_century)
            ));
        } else if !missing_tested.is_empty() {
            reason_parts.push(format!(
                "untested required years {}",
                format_u32_list(&missing_tested)
            ));
        }
        if reason_parts.is_empty() {
            reason_parts.push(findings.join("; "));
        }

        let reason = make_protocol_text(&format!(
            "Rejected by independent rule-based reviewer: {}.",
            reason_parts.join("; ")
        ))?;
        let evidence = make_protocol_text(&format!(
            "criteria=gregorian_leap_year_v1; expected=[2023:false, 2024:true, 1900:false, 2000:true, 2100:false]; findings=[{}]",
            findings.join("; ")
        ))?;
        Ok(ReviewVerdict {
            decision: ResolutionDecision::Rejected,
            reason,
            evidence,
            findings,
        })
    }
}

pub fn explain_execution_failure(
    failure: &FailureDetail,
    artifact_digest: &Digest,
) -> Result<ReviewVerdict, ProtocolError> {
    let stage = sanitize_inline(&failure.stage);
    let error_code = sanitize_inline(&failure.error_code);
    let summary = sanitize_inline(&failure.summary);
    let diagnostic = sanitize_inline(&failure.diagnostic);

    let reason = make_protocol_text(&format!(
        "Execution failed during {stage} ({error_code}): {summary}; no deliverable candidate produced and success quality review was skipped."
    ))?;
    let evidence = make_protocol_text(&format!(
        "criteria=execution_failure_explanation_v1; stage={stage}; error_code={error_code}; diagnostic={diagnostic}; artifact_digest={artifact_digest}"
    ))?;
    Ok(ReviewVerdict {
        decision: ResolutionDecision::FailureExplained,
        reason,
        evidence,
        findings: vec![format!("execution failure {stage}/{error_code}: {summary}")],
    })
}

fn hex_nibble(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        10..=15 => (b'a' + (nibble - 10)) as char,
        _ => unreachable!(),
    }
}

fn format_u32_list(values: &[u32]) -> String {
    let parts: Vec<String> = values.iter().map(u32::to_string).collect();
    format!("[{}]", parts.join(", "))
}

fn sanitize_inline(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let code = ch as u32;
        if code < 0x20 || code == 0x7F {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out.trim().to_string()
}

fn make_protocol_text(raw: &str) -> Result<NonEmptyText, ProtocolError> {
    let sanitized = sanitize_inline(raw);
    let bounded = truncate_utf8_bytes(&sanitized, MAX_PROTOCOL_TEXT_BYTES);
    NonEmptyText::new(bounded)
}

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let suffix = "...";
    let limit = max_bytes.saturating_sub(suffix.len());
    let mut end = 0;
    for (idx, ch) in text.char_indices() {
        let next = idx + ch.len_utf8();
        if next <= limit {
            end = next;
        } else {
            break;
        }
    }
    let mut out = text[..end].trim_end().to_string();
    out.push_str(suffix);
    out
}
