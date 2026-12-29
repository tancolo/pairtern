//! A single text-only worker proposal. No paths or commands are interpreted.
use crate::{
    ArtifactPayload, DeliveryArtifact, DeliveryOutcome, Digest, MessageId, PROTOCOL_VERSION,
    RunRecord, SIMULATED_TASK_ID, SimulationScenario, Timestamp, compute_sha256_digest,
    fixed_task_input_digest,
};
use serde::{Deserialize, Serialize};

pub const TASK: &str = "task-development-v1";
pub const MAX_PROMPT: usize = 32768;
pub const MAX_ANSWER: usize = 65536;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Proposal {
    pub text: String,
    pub model: String,
    pub total_tokens: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Submission {
    pub prompt: String,
    pub proposal: Option<Proposal>,
    pub failure: Option<String>,
}

pub(crate) type Worker<'a> = Box<dyn FnOnce(&str) -> Result<Proposal, &'static str> + 'a>;
pub(crate) enum Job<'a> {
    Simulation(SimulationScenario),
    Live { prompt: &'a str, worker: Worker<'a> },
}

impl Job<'_> {
    pub(crate) fn binding(&self) -> (&'static str, Digest) {
        match self {
            Self::Simulation(_) => (SIMULATED_TASK_ID, fixed_task_input_digest()),
            Self::Live { prompt, .. } => (TASK, compute_sha256_digest(prompt.as_bytes())),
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
        match (a.outcome, &self.proposal, &self.failure) {
            (DeliveryOutcome::Success, Some(p), None)
                if !p.text.trim().is_empty()
                    && p.text.len() <= MAX_ANSWER
                    && !p.model.is_empty() =>
            {
                Ok(())
            }
            (DeliveryOutcome::Failure, None, Some(code))
                if !code.is_empty()
                    && code.len() <= 64
                    && code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') =>
            {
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
    let (outcome, proposal, failure) = match result {
        Ok(p) => (DeliveryOutcome::Success, Some(p), None),
        Err(code) => (DeliveryOutcome::Failure, None, Some(code.into())),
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
