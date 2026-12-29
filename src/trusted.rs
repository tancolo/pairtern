use crate::start_handoff;
use crate::{
    EventId, HandoffError, HandoffStartOptions, HandoffStartReport, HostContext,
    HostDispatchResult, HostError, MessageId, NotificationEvent, NotificationHost,
    NotificationReceiptState, RunId, SafeReasonCode, SessionUuid, TaskId,
    build_safe_notification_message, generate_unique_run_id, inspect_handoff_notification,
};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// Routing identity supplied by the trusted caller. This does not authenticate an OS user.
pub struct OriginBinding(HostContext);

impl OriginBinding {
    pub fn resolve(raw: Option<&str>) -> Result<Self, HostError> {
        let uuid = SessionUuid::normalize(raw.ok_or(HostError::MissingSessionUuid)?)?;
        HostContext::new(uuid.as_str(), uuid.as_str()).map(Self)
    }

    pub fn context(&self) -> &HostContext {
        &self.0
    }
}

#[derive(Debug)]
pub enum StartError {
    Origin(HostError),
    Preflight,
    Core(HandoffError),
    Integrity(RunId),
}

/// A one-use value, never parsed from an event or persisted as a capability.
pub struct VerifiedQueueRequest {
    target: SessionUuid,
    event: EventId,
    run: RunId,
    task: TaskId,
    message: MessageId,
}

impl VerifiedQueueRequest {
    pub fn arguments(self) -> [String; 5] {
        let text =
            build_safe_notification_message(&self.event, &self.run, &self.task, &self.message)
                .expect("validated identifiers form a bounded nonempty message");
        [
            "queue".into(),
            "--thread".into(),
            self.target.as_str().into(),
            "--message".into(),
            text.as_str().into(),
        ]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportObservation {
    CleanExit,
    LaunchBlocked,
    SpawnFailed,
    ConfirmedRejection,
    TimedOut,
    DiagnosticWarning,
    AmbiguousExit,
    ProcessUnknown,
}

impl TransportObservation {
    fn result(self, elapsed_ms: u64) -> HostDispatchResult {
        use TransportObservation::*;
        let code = |s| SafeReasonCode::new(s).expect("fixed reason code");
        let reject = |s| HostDispatchResult::Rejected {
            reason_code: code(s),
            elapsed_ms,
        };
        let unknown = |s| HostDispatchResult::Unknown {
            reason_code: code(s),
            elapsed_ms,
        };
        match self {
            CleanExit => HostDispatchResult::Accepted { elapsed_ms },
            LaunchBlocked => reject("launch_blocked"),
            SpawnFailed => reject("spawn_failed"),
            ConfirmedRejection => reject("host_rejected"),
            TimedOut => HostDispatchResult::Timeout { elapsed_ms },
            DiagnosticWarning => unknown("diagnostic_warning"),
            AmbiguousExit => unknown("ambiguous_exit"),
            ProcessUnknown => unknown("process_unknown"),
        }
    }
}

struct InitialDispatchPermit<F> {
    run: RunId,
    send: F,
}

// Only start_handoff's exclusive intent winner receives this private adapter.
struct InitialHost<'a, F> {
    base: &'a Path,
    origin: &'a HostContext,
    permit: Mutex<Option<InitialDispatchPermit<F>>>,
    integrity_failure: AtomicBool,
}

impl<F: FnOnce(VerifiedQueueRequest) -> TransportObservation> NotificationHost
    for InitialHost<'_, F>
{
    fn notify_origin(&self, target: &HostContext, event: &NotificationEvent) -> HostDispatchResult {
        let started = Instant::now();
        let reject = || {
            self.integrity_failure.store(true, Ordering::Release);
            HostDispatchResult::Rejected {
                reason_code: SafeReasonCode::new("binding_conflict").unwrap(),
                elapsed_ms: 0,
            }
        };
        // Drop the lock before any I/O, including reentrant takeover.
        let Some(permit) = self.permit.lock().ok().and_then(|mut slot| slot.take()) else {
            return reject();
        };
        if target != self.origin || event.run_id != permit.run {
            return reject();
        }
        let Ok(state) = inspect_handoff_notification(self.base, self.origin, &permit.run) else {
            return reject();
        };
        // Inspection checks the persisted event digest, canonical text and artifact bytes.
        if state.receipt != NotificationReceiptState::MissingUnknown
            || state.intent.to_event() != *event
        {
            return reject();
        }
        let request = VerifiedQueueRequest {
            target: self.origin.session_uuid().clone(),
            event: event.event_id.clone(),
            run: permit.run,
            task: event.task_id.clone(),
            message: event.message_id.clone(),
        };
        let observed = (permit.send)(request);
        observed.result(started.elapsed().as_millis().try_into().unwrap_or(u64::MAX))
    }
}

/// Injected transport for offline callers. No native launcher is exposed by this API.
pub fn start_with_transport(
    base: &Path,
    origin: &OriginBinding,
    options: HandoffStartOptions,
    send: impl FnOnce(VerifiedQueueRequest) -> TransportObservation,
) -> Result<HandoffStartReport, StartError> {
    let run = match options.run_id {
        Some(id) => id,
        None => generate_unique_run_id().map_err(|e| StartError::Core(e.into()))?,
    };
    with_bound_transport(base, origin, run.clone(), send, |host| {
        start_handoff(
            base,
            origin.context(),
            HandoffStartOptions::with_run_id(options.scenario, run),
            host,
        )
    })
}

pub(crate) fn with_bound_transport(
    base: &Path,
    origin: &OriginBinding,
    run: RunId,
    send: impl FnOnce(VerifiedQueueRequest) -> TransportObservation,
    start: impl FnOnce(&dyn NotificationHost) -> Result<HandoffStartReport, HandoffError>,
) -> Result<HandoffStartReport, StartError> {
    let host = InitialHost {
        base,
        origin: origin.context(),
        permit: Mutex::new(Some(InitialDispatchPermit {
            run: run.clone(),
            send,
        })),
        integrity_failure: AtomicBool::new(false),
    };
    let result = start(&host).map_err(StartError::Core)?;
    if host.integrity_failure.load(Ordering::Acquire) || !result.notification_dispatched {
        return Err(StartError::Integrity(run));
    }
    Ok(result)
}
