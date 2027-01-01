//! Windows queue boundary. No installed host is approved by default.
use crate::trusted::{
    OriginBinding, StartError, TransportObservation as Observation, VerifiedQueueRequest,
    start_with_transport,
};
use crate::{HandoffStartOptions, HandoffStartReport};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use std::{sync::mpsc, thread};

struct TrustedLaunchPolicy<'a> {
    executable: &'a str,
    sha256: [u8; 32],
    directory: &'a str,
    environment: &'a [(&'a str, &'a str)],
}

// Enable only after a separate host review. No CLI, environment or project override.
const APPROVED: Option<TrustedLaunchPolicy<'static>> = None;
const TIMEOUT: Duration = Duration::from_secs(25);
const STDERR_LIMIT: u64 = 4096;

fn trusted_path(path: &Path) -> bool {
    path.is_absolute()
        && path
            .ancestors()
            .all(|p| fs::symlink_metadata(p).is_ok_and(|m| m.file_attributes() & 0x400 == 0))
}

impl TrustedLaunchPolicy<'_> {
    fn verify(&self) -> Option<File> {
        self.verify_detailed().ok()
    }

    fn verify_detailed(&self) -> Result<File, &'static str> {
        let exe = Path::new(self.executable);
        let cwd = Path::new(self.directory);
        if !trusted_path(exe)
            || !trusted_path(cwd)
            || !cwd.is_dir()
            || exe.file_name().and_then(|n| n.to_str()) != Some("codex.exe")
        {
            return Err("invalid_path");
        }
        self.open_pinned(exe)
    }

    fn open_pinned(&self, exe: &Path) -> Result<File, &'static str> {
        // Deny concurrent write/delete sharing through process creation.
        let mut file = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(exe)
            .map_err(|_| "inaccessible")?;
        if !file.metadata().map_err(|_| "inaccessible")?.is_file() {
            return Err("invalid_path");
        }
        let mut hash = Sha256::new();
        io::copy(&mut file, &mut hash).map_err(|_| "inaccessible")?;
        (<[u8; 32]>::from(hash.finalize()) == self.sha256)
            .then_some(file)
            .ok_or("digest_changed")
    }
}

#[path = "live.rs"]
mod live;
#[path = "worktree.rs"]
pub mod worktree;
pub use live::{
    ContextMode, DEFAULT_VERIFIED_AGY_VERSION, LIVE_MAX_LINE_BYTES, LIVE_READ_CHUNK_BYTES, MODEL,
    STDERR_BYTE_LIMIT, STDOUT_BYTE_LIMIT, capture_agy, check_context_for_mode, develop,
    develop_bundle, develop_bundle_with_store_registration, develop_with_store_registration,
    doctor, doctor_report, drain_stream_incremental, execute_proposal_monitored_with_deps,
    execute_proposal_monitored_with_hooks, execute_proposal_monitored_with_on_run_created,
    inspect_profile_candidates, parse_agy_live_event, preflight_cli_args, print_profile,
    proposal_invocation_args, proposal_settings_json, setup_interactive, validate_profile_json,
    worktree_invocation_args, worktree_settings_json,
};
pub use worktree::{run_worktree, run_worktree_with_store_registration};
struct NativeTransport<'a>(TrustedLaunchPolicy<'a>);

impl NativeTransport<'_> {
    fn send(self, request: VerifiedQueueRequest) -> Observation {
        let policy = self.0;
        let Some(_lock) = policy.verify() else {
            return Observation::LaunchBlocked;
        };
        let deadline = Instant::now() + TIMEOUT;
        let mut child = match Command::new(policy.executable)
            .args(request.arguments())
            .current_dir(policy.directory)
            .env_clear()
            .envs(policy.environment.iter().copied())
            .creation_flags(0x08000000)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(_) => return Observation::SpawnFailed,
        };
        // Retain no diagnostics. Close the pipe on overflow.
        let mut stderr = child
            .stderr
            .take()
            .expect("piped stderr")
            .take(STDERR_LIMIT + 1);
        let (tx, rx) = mpsc::sync_channel(1);
        if thread::Builder::new()
            .spawn(move || {
                let _ = tx.send(io::copy(&mut stderr, &mut io::sink()));
            })
            .is_err()
        {
            let _ = child.kill();
            return Observation::ProcessUnknown;
        }
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        return Observation::AmbiguousExit;
                    }
                    return match rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    {
                        Ok(Ok(0)) => Observation::CleanExit,
                        Ok(Ok(_)) => Observation::DiagnosticWarning,
                        _ => Observation::ProcessUnknown,
                    };
                }
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                other => {
                    let stopped = child.kill().is_ok() && matches!(child.try_wait(), Ok(Some(_)));
                    return if stopped && other.is_ok() {
                        Observation::TimedOut
                    } else {
                        Observation::ProcessUnknown
                    };
                }
            }
        }
    }
}

/// Trusted entry only. Reject a missing policy before reserving a run.
pub fn start(base: &Path, options: HandoffStartOptions) -> Result<HandoffStartReport, StartError> {
    let policy = APPROVED.ok_or(StartError::Preflight)?;
    let raw = std::env::var("CODEX_THREAD_ID").ok();
    let binding = OriginBinding::resolve(raw.as_deref()).map_err(StartError::Origin)?;
    let _lock = policy.verify().ok_or(StartError::Preflight)?;
    start_with_transport(base, &binding, options, |request| {
        NativeTransport(policy).send(request)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_host_is_implicitly_approved() {
        let base = std::env::temp_dir().join(crate::generate_unique_run_id().unwrap().as_str());
        assert!(!base.try_exists().unwrap());
        assert!(matches!(
            start(
                &base,
                HandoffStartOptions::new(crate::SimulationScenario::Correct)
            ),
            Err(StartError::Preflight)
        ));
        assert!(!base.try_exists().unwrap());
    }

    #[test]
    fn policy_rejects_relative_path_and_wrong_digest() {
        let mut policy = TrustedLaunchPolicy {
            executable: "codex.exe",
            directory: ".",
            environment: &[],
            sha256: [0; 32],
        };
        assert!(policy.verify().is_none());
        let root = std::env::temp_dir().join(crate::generate_unique_run_id().unwrap().as_str());
        fs::create_dir(&root).unwrap();
        let exe = root.join("codex.exe");
        fs::write(&exe, b"non-executable fixture").unwrap();
        policy.executable = exe.to_str().unwrap();
        policy.directory = root.to_str().unwrap();
        assert!(policy.open_pinned(&exe).is_err());
        assert!(policy.verify().is_none());
        policy.sha256 = Sha256::digest(b"non-executable fixture").into();
        assert!(policy.open_pinned(&exe).is_ok());
        // A sandbox may grant access to the fixture but not its ancestors.
        let mut accessible = true;
        for path in exe.ancestors() {
            match fs::symlink_metadata(path) {
                Ok(meta) => assert_eq!(meta.file_attributes() & 0x400, 0),
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => accessible = false,
                Err(error) => panic!("unexpected metadata error: {error}"),
            }
        }
        assert_eq!(policy.verify().is_some(), accessible);
        fs::remove_file(exe).unwrap();
        fs::remove_dir(root).unwrap();
    }
}
