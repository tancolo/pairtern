//! A single text-only worker proposal. No paths or commands are interpreted.
use crate::monitor::MonitorActor;
use crate::monitor_storage::{
    LiveLineParserFn, MonitorLiveSink, MonitorSessionConfig, MonitorSessionHooks,
};
use crate::{
    ArtifactPayload, DeliveryArtifact, DeliveryOutcome, Digest, MessageId, PROTOCOL_VERSION,
    RunRecord, SIMULATED_TASK_ID, SessionUuid, SimulationScenario, Timestamp,
    compute_sha256_digest, fixed_task_input_digest, is_valid_sha256_digest,
};
use serde::{Deserialize, Serialize};

pub const TASK: &str = "task-development-v1";
pub const MAX_PROMPT: usize = 32768;
pub const MAX_ANSWER: usize = 65536;
pub const FAILURE_DETAILS_SCHEMA: &str = "pairtern.worktree.failure.v1";
pub const MAX_FAILURE_OFFENDING_PATHS: usize = 16;
const MAX_FAILURE_PATH_LEN: usize = 260;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Proposal {
    pub text: String,
    pub model: String,
    pub total_tokens: Option<u64>,
}

/// Bounded failure details stored behind claim/evidence for failed worktree deliveries.
/// Never interpolated into notifications; historical records without this field remain valid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailureDetails {
    pub schema: String,
    pub stage: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validated_session: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub offending_paths: Vec<String>,
    #[serde(default)]
    pub offending_paths_truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_digest: Option<String>,
    pub incomplete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail_code: Option<String>,
}

impl FailureDetails {
    pub fn validate(&self) -> Result<(), String> {
        if self.schema != FAILURE_DETAILS_SCHEMA {
            return Err("invalid failure details schema".into());
        }
        if !is_safe_code(&self.stage) {
            return Err("invalid failure details stage".into());
        }
        if let Some(session) = &self.validated_session
            && SessionUuid::parse_canonical(session).is_err()
        {
            return Err("invalid failure details validated_session".into());
        }
        if self.offending_paths.len() > MAX_FAILURE_OFFENDING_PATHS {
            return Err("too many failure offending_paths".into());
        }
        for path in &self.offending_paths {
            if !is_safe_relative_failure_path(path) {
                return Err("unsafe failure offending_path".into());
            }
        }
        for raw in [&self.baseline_digest, &self.observed_digest]
            .into_iter()
            .flatten()
        {
            let d = Digest::new(raw.as_str()).map_err(|_| "invalid failure digest")?;
            if !is_valid_sha256_digest(&d) {
                return Err("invalid failure sha256 digest".into());
            }
        }
        if let Some(code) = &self.detail_code
            && !is_safe_code(code)
        {
            return Err("invalid failure detail_code".into());
        }
        Ok(())
    }
}

fn is_safe_code(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= 64
        && code
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn is_safe_relative_failure_path(path: &str) -> bool {
    if path.is_empty()
        || path.len() > MAX_FAILURE_PATH_LEN
        || path != path.trim()
        || path.bytes().any(|b| b < 0x20 || b == 0x7F)
        || path.contains('\\')
        || path.contains(':')
        || path.starts_with('/')
        || path.ends_with('/')
    {
        return false;
    }
    path.split('/')
        .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Submission {
    pub prompt: String,
    pub proposal: Option<Proposal>,
    pub failure: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_details: Option<FailureDetails>,
}

pub(crate) struct WorkerFailure {
    pub code: &'static str,
    pub details: Option<Box<FailureDetails>>,
}

pub(crate) type OnRunCreatedHook = Box<dyn FnOnce(&std::path::Path) + Send + 'static>;

pub(crate) struct MonitorLaunchSpec {
    pub mode: String,
    pub orchestrator: MonitorActor,
    pub executor: MonitorActor,
    pub workspace_label: Option<String>,
    pub task_code: Option<String>,
    pub task_title: Option<String>,
    pub allowed: Option<Vec<String>>,
    pub timeout_secs: Option<u64>,
    pub line_parser: Option<LiveLineParserFn>,
    pub session_config: Option<MonitorSessionConfig>,
    pub session_hooks: Option<MonitorSessionHooks>,
    pub on_run_created: Option<OnRunCreatedHook>,
}

#[cfg(test)]
pub(crate) type Worker<'a> = Box<dyn FnOnce(&str) -> Result<Proposal, &'static str> + 'a>;
pub(crate) type MonitoredWorker<'a> =
    Box<dyn FnOnce(&str, Option<MonitorLiveSink>) -> Result<Proposal, &'static str> + 'a>;
pub(crate) type MonitoredDetailedWorker<'a> =
    Box<dyn FnOnce(&str, Option<MonitorLiveSink>) -> Result<Proposal, WorkerFailure> + 'a>;
pub(crate) enum Job<'a> {
    Simulation(SimulationScenario),
    #[cfg(test)]
    Live {
        prompt: &'a str,
        worker: Worker<'a>,
    },
    MonitoredLive {
        prompt: &'a str,
        monitor: MonitorLaunchSpec,
        worker: MonitoredWorker<'a>,
    },
    MonitoredLiveDetailed {
        prompt: &'a str,
        monitor: MonitorLaunchSpec,
        worker: MonitoredDetailedWorker<'a>,
    },
}

impl Job<'_> {
    pub(crate) fn binding(&self) -> (&'static str, Digest) {
        match self {
            Self::Simulation(_) => (SIMULATED_TASK_ID, fixed_task_input_digest()),
            #[cfg(test)]
            Self::Live { prompt, .. } => (TASK, compute_sha256_digest(prompt.as_bytes())),
            Self::MonitoredLive { prompt, .. } | Self::MonitoredLiveDetailed { prompt, .. } => {
                (TASK, compute_sha256_digest(prompt.as_bytes()))
            }
        }
    }
}
impl Submission {
    pub(crate) fn validate(&self, a: &DeliveryArtifact) -> Result<(), String> {
        if self.prompt.trim().is_empty()
            || self.prompt.len() > MAX_PROMPT
            || compute_sha256_digest(self.prompt.as_bytes()) != a.input_digest
        {
            return Err("invalid development request".into());
        }
        match (
            a.outcome,
            &self.proposal,
            &self.failure,
            &self.failure_details,
        ) {
            (DeliveryOutcome::Success, Some(p), None, None)
                if !p.text.trim().is_empty()
                    && p.text.len() <= MAX_ANSWER
                    && !p.model.is_empty() =>
            {
                Ok(())
            }
            (DeliveryOutcome::Failure, None, Some(code), details)
                if !code.is_empty()
                    && code.len() <= 64
                    && code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') =>
            {
                if let Some(d) = details {
                    d.validate()?;
                }
                Ok(())
            }
            _ => Err("invalid development delivery".into()),
        }
    }
}
pub(crate) fn artifact(
    run: &RunRecord,
    message: &MessageId,
    prompt: &str,
    result: Result<Proposal, &'static str>,
    produced_at: Timestamp,
) -> DeliveryArtifact {
    artifact_detailed(
        run,
        message,
        prompt,
        result.map_err(|code| WorkerFailure {
            code,
            details: None,
        }),
        produced_at,
    )
}

pub(crate) fn artifact_detailed(
    run: &RunRecord,
    message: &MessageId,
    prompt: &str,
    result: Result<Proposal, WorkerFailure>,
    produced_at: Timestamp,
) -> DeliveryArtifact {
    let (outcome, proposal, failure, failure_details) = match result {
        Ok(p) => (DeliveryOutcome::Success, Some(p), None, None),
        Err(err) => (
            DeliveryOutcome::Failure,
            None,
            Some(err.code.into()),
            err.details.map(|d| *d),
        ),
    };
    DeliveryArtifact {
        version: PROTOCOL_VERSION,
        run_id: run.run_id.clone(),
        task_id: run.task_id.clone(),
        origin_thread_id: run.origin_thread_id.clone(),
        message_id: message.clone(),
        input_digest: run.input_digest.clone(),
        outcome,
        scenario_label: "development".into(),
        produced_at,
        payload: ArtifactPayload::Development(Submission {
            prompt: prompt.into(),
            proposal,
            failure,
            failure_details,
        }),
    }
}

pub(crate) fn start_bound(
    base: &std::path::Path,
    origin: &crate::trusted::OriginBinding,
    run: crate::RunId,
    job: Job<'_>,
    send: impl FnOnce(crate::trusted::VerifiedQueueRequest) -> crate::trusted::TransportObservation,
) -> Result<crate::HandoffStartReport, crate::trusted::StartError> {
    crate::trusted::with_bound_transport(base, origin, run.clone(), send, |host| {
        crate::handoff::start_job(
            base,
            origin.context(),
            Some(run),
            job,
            &crate::W02ProtocolBackend,
            &mut crate::UtcClock::new(),
            host,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        trusted::{OriginBinding, TransportObservation},
        *,
    };
    #[test]
    fn proposals_require_independent_review_and_exact_prompt() {
        for failed in [false, true] {
            let id = generate_unique_run_id().unwrap();
            let dir = std::env::temp_dir().join(id.as_str());
            std::fs::create_dir(&dir).unwrap();
            let who = OriginBinding::resolve(Some("55aa55aa-1bbc-4abc-a123-f12345678912")).unwrap();
            let text = "private original requirement";
            let mut calls = 0;
            let result = crate::development::start_bound(
                &dir,
                &who,
                id.clone(),
                Job::Live {
                    prompt: text,
                    worker: Box::new(|s| {
                        assert_eq!(s, text);
                        if failed {
                            Err("provider_timeout")
                        } else {
                            Ok(Proposal {
                                text: "private proposal".into(),
                                total_tokens: Some(24),
                                model: "test".into(),
                            })
                        }
                    }),
                },
                |req| {
                    calls += 1;
                    let args = req.arguments();
                    assert!(args[4].contains(TASK) && !args[4].contains("private"));
                    TransportObservation::CleanExit
                },
            )
            .unwrap();
            assert!(result.notification_accepted());
            assert_eq!(calls, 1);
            assert_eq!(result.delivery_outcome == DeliveryOutcome::Failure, failed);
            assert!(
                crate::development::start_bound(
                    &dir,
                    &who,
                    id.clone(),
                    Job::Live {
                        prompt: text,
                        worker: Box::new(|_| panic!("duplicate worker"))
                    },
                    |_| panic!("duplicate send")
                )
                .is_err()
            );
            let c = claim_handoff(&dir, who.context(), &id)
                .unwrap()
                .claim_receipt;
            let review = load_review_evidence(&dir, who.context(), &c).unwrap();
            assert!(review.original_task_criteria.task_spec_json.contains(text));
            let UntrustedDeliveryEvidence::Development(mut evidence) = review.untrusted_evidence
            else {
                panic!()
            };
            assert_eq!(evidence.failure.is_some(), failed);
            let path = artifact_path(&dir, &id);
            let raw = std::fs::read(&path).unwrap();
            evidence.prompt.push('x');
            assert!(
                evidence
                    .validate(&serde_json::from_slice(&raw).unwrap())
                    .is_err()
            );
            std::fs::write(&path, b"{}").unwrap();
            assert!(load_review_evidence(&dir, who.context(), &c).is_err());
            std::fs::write(&path, raw).unwrap();
            let submit = |decision| ExternalReviewSubmission {
                claim_receipt: c.clone(),
                decision,
                reason: NonEmptyText::new("independent review").unwrap(),
                evidence: NonEmptyText::new("checked output").unwrap(),
            };
            if failed {
                assert!(
                    finish_handoff(&dir, who.context(), submit(ResolutionDecision::Accepted))
                        .is_err()
                );
            }
            let choice = if failed {
                ResolutionDecision::FailureExplained
            } else {
                ResolutionDecision::Accepted
            };
            finish_handoff(&dir, who.context(), submit(choice)).unwrap();
            assert!(finish_handoff(&dir, who.context(), submit(choice)).is_err());
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
}
