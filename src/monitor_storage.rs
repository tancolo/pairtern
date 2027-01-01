//! Safe sidecar storage, exclusive Windows liveness lock (`alive.lock`), atomic `live.json`
//! replacement, read-only validation, and non-blocking background monitor session writer.
//!
//! All monitor sidecar files reside strictly under `<store_root>/.pairtern/monitor/<run_id>/`.
//! Readers never create files or directories, and sidecar failures never affect formal records.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;

use crate::monitor::{
    LastPreflightError, LivenessState, MAX_MONITOR_DISPLAY_BYTES, MAX_MONITOR_LIVE_BYTES,
    MAX_MONITOR_META_BYTES, MAX_PREFLIGHT_ERROR_BYTES, MonitorAggregator, MonitorDisplayKind,
    MonitorDisplayRecord, MonitorEventKind, MonitorLive, MonitorMeta, MonitorStage,
    NormalizedMonitorEvent, ParsedMonitorEvent, current_utc_timestamp, current_utc_unix_secs,
    enforce_live_byte_budget, format_utc_rfc3339, parse_rfc3339_unix_secs,
};
use crate::notification::reject_duplicate_json_keys;
use crate::protocol::{Digest, ProtocolError, RunId, Timestamp};
use crate::simulation::compute_sha256_digest;
use crate::storage::{DELIVERY_FILE, RESOLUTION_FILE, RUN_FILE, RUNS_DIR_NAME, STORE_DIR_NAME};
use crate::workflow::is_reparse_or_symlink;

pub const MONITOR_DIR_NAME: &str = "monitor";
pub const MONITOR_META_FILE: &str = "meta.json";
pub const MONITOR_LIVE_FILE: &str = "live.json";
pub const MONITOR_ALIVE_LOCK_FILE: &str = "alive.lock";
pub const MONITOR_PREFLIGHT_ERROR_FILE: &str = "last_preflight_error.json";
pub const MONITOR_DISPLAY_TASK_FILE: &str = "display_task.json";
pub const MONITOR_DISPLAY_DELIVERY_FILE: &str = "display_delivery.json";
pub const MONITOR_DISPLAY_REVIEW_FILE: &str = "display_review.json";

const MAX_FORMAL_RECORD_HASH_BYTES: u64 = 1024 * 1024;

pub const LIVE_THROTTLE_INTERVAL: Duration = Duration::from_secs(1);
pub const DEFAULT_MONITOR_QUEUE_CAPACITY: usize = 64;

const MONITOR_TEMP_PREFIX: &str = ".pairtern-mon-tmp-";

static MON_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub(crate) struct LoadedMonitorSidecar {
    pub meta: Option<MonitorMeta>,
    pub meta_corrupt: bool,
    pub live: Option<MonitorLive>,
    pub liveness: LivenessState,
    pub degraded: bool,
}

impl LoadedMonitorSidecar {
    pub(crate) fn empty() -> Self {
        Self {
            meta: None,
            meta_corrupt: false,
            live: None,
            liveness: LivenessState::NotObserved,
            degraded: false,
        }
    }
}

pub fn monitor_run_dir(base_path: &Path, run_id: &RunId) -> PathBuf {
    base_path
        .join(STORE_DIR_NAME)
        .join(MONITOR_DIR_NAME)
        .join(run_id.as_str())
}

pub fn monitor_meta_path(base_path: &Path, run_id: &RunId) -> PathBuf {
    monitor_run_dir(base_path, run_id).join(MONITOR_META_FILE)
}

pub fn monitor_live_path(base_path: &Path, run_id: &RunId) -> PathBuf {
    monitor_run_dir(base_path, run_id).join(MONITOR_LIVE_FILE)
}

pub fn monitor_alive_lock_path(base_path: &Path, run_id: &RunId) -> PathBuf {
    monitor_run_dir(base_path, run_id).join(MONITOR_ALIVE_LOCK_FILE)
}

pub fn monitor_preflight_error_path(base_path: &Path) -> PathBuf {
    base_path
        .join(STORE_DIR_NAME)
        .join(MONITOR_DIR_NAME)
        .join(MONITOR_PREFLIGHT_ERROR_FILE)
}

pub fn monitor_display_file_name(kind: MonitorDisplayKind) -> &'static str {
    match kind {
        MonitorDisplayKind::Task => MONITOR_DISPLAY_TASK_FILE,
        MonitorDisplayKind::Delivery => MONITOR_DISPLAY_DELIVERY_FILE,
        MonitorDisplayKind::Review => MONITOR_DISPLAY_REVIEW_FILE,
    }
}

pub fn monitor_display_path(base_path: &Path, run_id: &RunId, kind: MonitorDisplayKind) -> PathBuf {
    monitor_run_dir(base_path, run_id).join(monitor_display_file_name(kind))
}

/// Validates `base_path` and its ancestors for read-only monitor queries.
/// Returns `Ok(true)` if `base_path` exists as a safe directory, `Ok(false)` if missing,
/// and `Err(ProtocolError::UnsafePath)` if any component is a symlink/junction/reparse point
/// or non-directory.
pub(crate) fn verify_monitor_query_base_path(base_path: &Path) -> Result<bool, ProtocolError> {
    for ancestor in base_path.ancestors().skip(1) {
        if ancestor.as_os_str().is_empty() || ancestor.parent().is_none() {
            break;
        }
        match fs::symlink_metadata(ancestor) {
            Ok(meta) => {
                if is_reparse_or_symlink(&meta) {
                    return Err(ProtocolError::UnsafePath {
                        path: "base_path_ancestor".to_string(),
                        reason:
                            "an ancestor of store root is a symlink, junction, or reparse point"
                                .to_string(),
                    });
                }
                if !meta.is_dir() {
                    return Err(ProtocolError::UnsafePath {
                        path: "base_path_ancestor".to_string(),
                        reason: "an ancestor of store root is not a directory".to_string(),
                    });
                }
            }
            Err(err)
                if err.kind() == io::ErrorKind::NotFound
                    || err.kind() == io::ErrorKind::PermissionDenied => {}
            Err(err) => {
                return Err(ProtocolError::Io {
                    operation: "inspect store root ancestor",
                    message: err.to_string(),
                });
            }
        }
    }

    match fs::symlink_metadata(base_path) {
        Ok(meta) => {
            if is_reparse_or_symlink(&meta) {
                return Err(ProtocolError::UnsafePath {
                    path: base_path.display().to_string(),
                    reason: "store base path is a symlink, junction, or reparse point".to_string(),
                });
            }
            if !meta.is_dir() {
                return Err(ProtocolError::UnsafePath {
                    path: base_path.display().to_string(),
                    reason: "store base path is not a directory".to_string(),
                });
            }
            Ok(true)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(ProtocolError::Io {
            operation: "inspect store base path",
            message: err.to_string(),
        }),
    }
}

fn find_exact_child_safe(
    parent: &Path,
    expected: &str,
) -> Result<Option<(PathBuf, fs::Metadata)>, &'static str> {
    let read_dir = match fs::read_dir(parent) {
        Ok(rd) => rd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("io_error"),
    };
    let expected_os = OsStr::new(expected);
    let mut matched = None;
    for entry_res in read_dir {
        let entry = entry_res.map_err(|_| "io_error")?;
        let name = entry.file_name();
        if name == expected_os {
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).map_err(|_| "io_error")?;
            if is_reparse_or_symlink(&meta) {
                return Err("unsafe_reparse_point");
            }
            matched = Some((path, meta));
        } else if name.to_string_lossy().eq_ignore_ascii_case(expected) {
            return Err("case_alias_conflict");
        }
    }
    Ok(matched)
}

fn resolve_existing_monitor_root_readonly(
    base_path: &Path,
) -> Result<Option<PathBuf>, &'static str> {
    if !verify_monitor_query_base_path(base_path).map_err(|_| "unsafe_base_path")? {
        return Ok(None);
    }
    let Some((store_dir, store_meta)) = find_exact_child_safe(base_path, STORE_DIR_NAME)? else {
        return Ok(None);
    };
    if !store_meta.is_dir() {
        return Err("not_a_dir");
    }
    let Some((mon_dir, mon_meta)) = find_exact_child_safe(&store_dir, MONITOR_DIR_NAME)? else {
        return Ok(None);
    };
    if !mon_meta.is_dir() {
        return Err("not_a_dir");
    }
    Ok(Some(mon_dir))
}

fn resolve_existing_run_monitor_dir_readonly(
    base_path: &Path,
    run_id: &RunId,
) -> Result<Option<PathBuf>, &'static str> {
    let Some(mon_root) = resolve_existing_monitor_root_readonly(base_path)? else {
        return Ok(None);
    };
    let Some((run_dir, run_meta)) = find_exact_child_safe(&mon_root, run_id.as_str())? else {
        return Ok(None);
    };
    if !run_meta.is_dir() {
        return Err("not_a_dir");
    }
    Ok(Some(run_dir))
}

fn ensure_child_dir_safe(parent: &Path, child_name: &str) -> Result<PathBuf, &'static str> {
    if let Some((path, meta)) = find_exact_child_safe(parent, child_name)? {
        if !meta.is_dir() {
            return Err("not_a_dir");
        }
        return Ok(path);
    }
    let target = parent.join(child_name);
    match fs::create_dir(&target) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err("io_error"),
    }
    match find_exact_child_safe(parent, child_name)? {
        Some((path, meta)) if meta.is_dir() => Ok(path),
        _ => Err("unsafe_dir"),
    }
}

fn ensure_run_monitor_dir(base_path: &Path, run_id: &RunId) -> Result<PathBuf, &'static str> {
    if !verify_monitor_query_base_path(base_path).map_err(|_| "unsafe_base_path")? {
        return Err("base_missing");
    }
    let store_dir = ensure_child_dir_safe(base_path, STORE_DIR_NAME)?;
    let mon_root = ensure_child_dir_safe(&store_dir, MONITOR_DIR_NAME)?;
    ensure_child_dir_safe(&mon_root, run_id.as_str())
}

fn read_bounded_json_strict<T: DeserializeOwned>(
    parent_dir: &Path,
    file_name: &str,
    max_bytes: u64,
) -> Result<Option<T>, &'static str> {
    let Some((path, meta)) = find_exact_child_safe(parent_dir, file_name)? else {
        return Ok(None);
    };
    if !meta.is_file() {
        return Err("not_a_file");
    }
    if meta.len() > max_bytes {
        return Err("file_too_large");
    }
    let file = File::open(&path).map_err(|_| "io_error")?;
    let handle_meta = file.metadata().map_err(|_| "io_error")?;
    if is_reparse_or_symlink(&handle_meta) || !handle_meta.is_file() {
        return Err("unsafe_handle");
    }
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(max_bytes + 1)
        .read_to_end(&mut buf)
        .map_err(|_| "io_error")?;
    if buf.len() as u64 > max_bytes {
        return Err("file_too_large");
    }
    let text = String::from_utf8(buf).map_err(|_| "invalid_utf8")?;
    reject_duplicate_json_keys(&text).map_err(|_| "duplicate_or_invalid_json")?;
    serde_json::from_str::<T>(&text)
        .map(Some)
        .map_err(|_| "invalid_schema")
}

/// Strictly read-only probe of `<store_root>/.pairtern/monitor/<run_id>/alive.lock`.
///
/// Never creates, modifies, or deletes any file or directory.
/// On Windows, sharing violation (OS error 32) indicates an active exclusive holder
/// (`share_mode(0)`). Opening cleanly indicates a stale lock file left behind after exit.
pub fn probe_alive_lock(base_path: &Path, run_id: &RunId) -> LivenessState {
    let run_dir = match resolve_existing_run_monitor_dir_readonly(base_path, run_id) {
        Ok(Some(dir)) => dir,
        Ok(None) => return LivenessState::NotObserved,
        Err(_) => return LivenessState::Unknown,
    };
    probe_alive_lock_in_dir(&run_dir)
}

fn probe_alive_lock_in_dir(run_dir: &Path) -> LivenessState {
    let (lock_path, meta) = match find_exact_child_safe(run_dir, MONITOR_ALIVE_LOCK_FILE) {
        Ok(Some(found)) => found,
        Ok(None) => return LivenessState::NotObserved,
        Err(_) => return LivenessState::Unknown,
    };
    if !meta.is_file() {
        return LivenessState::Unknown;
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const ERROR_SHARING_VIOLATION: i32 = 32;
        const ERROR_LOCK_VIOLATION: i32 = 33;
        const FILE_SHARE_ALL: u32 = 1 | 2 | 4;

        match OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_ALL)
            .open(&lock_path)
        {
            Ok(file) => {
                drop(file);
                LivenessState::StaleLock
            }
            Err(err)
                if err.raw_os_error() == Some(ERROR_SHARING_VIOLATION)
                    || err.raw_os_error() == Some(ERROR_LOCK_VIOLATION) =>
            {
                LivenessState::LockHeld
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => LivenessState::NotObserved,
            Err(_) => LivenessState::Unknown,
        }
    }
    #[cfg(not(windows))]
    {
        match OpenOptions::new().read(true).open(&lock_path) {
            Ok(file) => {
                drop(file);
                LivenessState::StaleLock
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => LivenessState::NotObserved,
            Err(_) => LivenessState::Unknown,
        }
    }
}

pub(crate) fn read_monitor_sidecar_readonly(
    base_path: &Path,
    run_id: &RunId,
) -> LoadedMonitorSidecar {
    let run_dir = match resolve_existing_run_monitor_dir_readonly(base_path, run_id) {
        Ok(Some(dir)) => dir,
        Ok(None) => return LoadedMonitorSidecar::empty(),
        Err(_) => {
            return LoadedMonitorSidecar {
                meta: None,
                meta_corrupt: true,
                live: None,
                liveness: LivenessState::Unknown,
                degraded: true,
            };
        }
    };

    let mut degraded = false;
    let mut meta_corrupt = false;

    let meta = match read_bounded_json_strict::<MonitorMeta>(
        &run_dir,
        MONITOR_META_FILE,
        MAX_MONITOR_META_BYTES,
    ) {
        Ok(Some(m)) => {
            if m.validate(run_id).is_ok() {
                Some(m)
            } else {
                degraded = true;
                meta_corrupt = true;
                None
            }
        }
        Ok(None) => None,
        Err(_) => {
            degraded = true;
            meta_corrupt = true;
            None
        }
    };

    let live = match read_bounded_json_strict::<MonitorLive>(
        &run_dir,
        MONITOR_LIVE_FILE,
        MAX_MONITOR_LIVE_BYTES,
    ) {
        Ok(Some(l)) => {
            if l.validate(run_id).is_ok() {
                Some(l)
            } else {
                degraded = true;
                None
            }
        }
        Ok(None) => None,
        Err(_) => {
            degraded = true;
            None
        }
    };

    let liveness = probe_alive_lock_in_dir(&run_dir);
    if liveness == LivenessState::Unknown {
        degraded = true;
    }

    LoadedMonitorSidecar {
        meta,
        meta_corrupt,
        live,
        liveness,
        degraded,
    }
}

pub(crate) fn read_last_preflight_error_readonly(base_path: &Path) -> Option<LastPreflightError> {
    let mon_root = resolve_existing_monitor_root_readonly(base_path).ok()??;
    let err = read_bounded_json_strict::<LastPreflightError>(
        &mon_root,
        MONITOR_PREFLIGHT_ERROR_FILE,
        MAX_PREFLIGHT_ERROR_BYTES,
    )
    .ok()??;
    err.validate().ok()?;
    Some(err)
}

/// Strictly read-only loader for an optional display-only full-text sidecar file under
/// `<store_root>/.pairtern/monitor/<run_id>/display_<kind>.json`.
///
/// Never creates, modifies, or deletes any file or directory. Rejects symlinks, junctions,
/// reparse points, case aliases, non-regular files, oversized payloads, NUL bytes, UTF-8 BOM,
/// invalid UTF-8, duplicate JSON keys, and unknown schema fields.
pub(crate) fn read_monitor_display_readonly(
    base_path: &Path,
    run_id: &RunId,
    kind: MonitorDisplayKind,
) -> Result<Option<MonitorDisplayRecord>, &'static str> {
    let run_dir = match resolve_existing_run_monitor_dir_readonly(base_path, run_id) {
        Ok(Some(dir)) => dir,
        Ok(None) => return Ok(None),
        Err("unsafe_base_path" | "unsafe_reparse_point" | "case_alias_conflict" | "not_a_dir") => {
            return Err("unsafe_path");
        }
        Err(_) => return Err("io_error"),
    };

    let file_name = monitor_display_file_name(kind);
    let Some((path, meta)) = (match find_exact_child_safe(&run_dir, file_name) {
        Ok(found) => found,
        Err("unsafe_reparse_point" | "case_alias_conflict") => return Err("unsafe_path"),
        Err(_) => return Err("io_error"),
    }) else {
        return Ok(None);
    };

    if !meta.is_file() {
        return Err("unsafe_path");
    }
    if meta.len() > MAX_MONITOR_DISPLAY_BYTES {
        return Err("too_large");
    }

    let file = File::open(&path).map_err(|_| "io_error")?;
    let handle_meta = file.metadata().map_err(|_| "io_error")?;
    if is_reparse_or_symlink(&handle_meta) || !handle_meta.is_file() {
        return Err("unsafe_path");
    }

    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(MAX_MONITOR_DISPLAY_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|_| "io_error")?;
    if buf.len() as u64 > MAX_MONITOR_DISPLAY_BYTES {
        return Err("too_large");
    }
    if buf.contains(&0) {
        return Err("invalid_encoding");
    }
    let text = String::from_utf8(buf).map_err(|_| "invalid_encoding")?;
    if text.starts_with('\u{FEFF}') {
        return Err("invalid_encoding");
    }
    reject_duplicate_json_keys(&text).map_err(|_| "corrupt_json")?;
    serde_json::from_str::<MonitorDisplayRecord>(&text)
        .map(Some)
        .map_err(|_| "invalid_schema")
}

/// Strictly read-only helper that reads one canonical formal protocol record
/// (`run.json`, `delivery.json`, or `resolution.json`), verifies it parses identically to the
/// already-validated `expected` record without duplicate JSON keys, and returns the exact SHA-256
/// digest of those verified on-disk bytes.
pub(crate) fn read_verified_formal_record_digest_readonly<T>(
    base_path: &Path,
    run_id: &RunId,
    file_name: &str,
    expected: &T,
) -> Result<Option<Digest>, &'static str>
where
    T: DeserializeOwned + PartialEq,
{
    if !matches!(file_name, RUN_FILE | DELIVERY_FILE | RESOLUTION_FILE) {
        return Err("disallowed_formal_file");
    }
    if !verify_monitor_query_base_path(base_path).map_err(|_| "unsafe_path")? {
        return Ok(None);
    }
    let Some((store_dir, store_meta)) = find_exact_child_safe(base_path, STORE_DIR_NAME)? else {
        return Ok(None);
    };
    if !store_meta.is_dir() {
        return Err("unsafe_path");
    }
    let Some((runs_dir, runs_meta)) = find_exact_child_safe(&store_dir, RUNS_DIR_NAME)? else {
        return Ok(None);
    };
    if !runs_meta.is_dir() {
        return Err("unsafe_path");
    }
    let Some((run_dir, run_meta)) = find_exact_child_safe(&runs_dir, run_id.as_str())? else {
        return Ok(None);
    };
    if !run_meta.is_dir() {
        return Err("unsafe_path");
    }
    let Some((path, meta)) = find_exact_child_safe(&run_dir, file_name)? else {
        return Ok(None);
    };
    if !meta.is_file() {
        return Err("unsafe_path");
    }
    if meta.len() > MAX_FORMAL_RECORD_HASH_BYTES {
        return Err("formal_record_too_large");
    }

    let file = File::open(&path).map_err(|_| "io_error")?;
    let handle_meta = file.metadata().map_err(|_| "io_error")?;
    if is_reparse_or_symlink(&handle_meta) || !handle_meta.is_file() {
        return Err("unsafe_path");
    }

    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(MAX_FORMAL_RECORD_HASH_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|_| "io_error")?;
    if buf.len() as u64 > MAX_FORMAL_RECORD_HASH_BYTES {
        return Err("formal_record_too_large");
    }
    if buf.contains(&0) {
        return Err("formal_record_corrupt");
    }
    let text = String::from_utf8(buf.clone()).map_err(|_| "formal_record_corrupt")?;
    reject_duplicate_json_keys(&text).map_err(|_| "formal_record_corrupt")?;
    let parsed: T = serde_json::from_str(&text).map_err(|_| "formal_record_corrupt")?;
    if &parsed != expected {
        return Err("formal_record_changed");
    }
    Ok(Some(compute_sha256_digest(&buf)))
}

/// Writes `meta.json` once (exclusive creation) inside `<store_root>/.pairtern/monitor/<run_id>/`.
pub fn write_monitor_meta_once(base_path: &Path, meta: &MonitorMeta) -> Result<(), &'static str> {
    meta.validate(&meta.run_id)?;
    let run_dir = ensure_run_monitor_dir(base_path, &meta.run_id)?;
    write_monitor_meta_once_in_dir(&run_dir, meta)
}

fn write_monitor_meta_once_in_dir(run_dir: &Path, meta: &MonitorMeta) -> Result<(), &'static str> {
    meta.validate(&meta.run_id)?;
    if let Some((_, existing_meta)) = find_exact_child_safe(run_dir, MONITOR_META_FILE)? {
        if !existing_meta.is_file() {
            return Err("not_a_file");
        }
        return Ok(());
    }
    let mut bytes = serde_json::to_vec(meta).map_err(|_| "serialize_failed")?;
    bytes.push(b'\n');
    if bytes.len() as u64 > MAX_MONITOR_META_BYTES {
        return Err("meta_too_large");
    }

    let tmp_path = unique_temp_path(run_dir, MONITOR_META_FILE);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .map_err(|_| "io_error")?;
    let write_res = file.write_all(&bytes).and_then(|()| file.flush());
    drop(file);
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
        return Err("io_error");
    }

    let target = run_dir.join(MONITOR_META_FILE);
    match fs::hard_link(&tmp_path, &target) {
        Ok(()) => {
            let _ = fs::remove_file(&tmp_path);
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(&tmp_path);
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            // Restricted environments may disallow hard links; publish via atomic rename if absent.
            if target.exists() {
                let _ = fs::remove_file(&tmp_path);
                Ok(())
            } else {
                match fs::rename(&tmp_path, &target) {
                    Ok(()) => Ok(()),
                    Err(_) => {
                        let _ = fs::remove_file(&tmp_path);
                        Err("io_error")
                    }
                }
            }
        }
        Err(_) => {
            let _ = fs::remove_file(&tmp_path);
            Err("io_error")
        }
    }
}

/// Atomically publishes `live.json` via unique temp file in the same directory + `fs::rename`.
/// Never deletes the existing target file before replacing; skips on rename conflict.
pub fn write_monitor_live_atomic(base_path: &Path, live: &MonitorLive) -> Result<(), &'static str> {
    let run_dir = ensure_run_monitor_dir(base_path, &live.run_id)?;
    write_live_atomic_in_dir(&run_dir, live)
}

fn write_live_atomic_in_dir(run_dir: &Path, live: &MonitorLive) -> Result<(), &'static str> {
    let mut bounded = live.clone();
    bounded.untrusted_provisional = true;
    enforce_live_byte_budget(&mut bounded);
    bounded.validate(&bounded.run_id)?;

    if let Some((_, existing_meta)) = find_exact_child_safe(run_dir, MONITOR_LIVE_FILE)?
        && !existing_meta.is_file()
    {
        return Err("not_a_file");
    }

    let mut bytes = serde_json::to_vec(&bounded).map_err(|_| "serialize_failed")?;
    bytes.push(b'\n');
    if bytes.len() as u64 > MAX_MONITOR_LIVE_BYTES {
        return Err("live_too_large");
    }

    let tmp_path = unique_temp_path(run_dir, MONITOR_LIVE_FILE);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .map_err(|_| "io_error")?;
    let write_res = file.write_all(&bytes).and_then(|()| file.flush());
    drop(file);
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
        return Err("io_error");
    }

    let target = run_dir.join(MONITOR_LIVE_FILE);
    match fs::rename(&tmp_path, &target) {
        Ok(()) => Ok(()),
        Err(_) => {
            let _ = fs::remove_file(&tmp_path);
            Err("rename_conflict")
        }
    }
}

/// Optional helper to atomically write `last_preflight_error.json` (<= 2048 bytes).
/// Not called automatically by CLI preflight failures so zero-write guarantees remain intact.
pub fn write_last_preflight_error(
    base_path: &Path,
    err: &LastPreflightError,
) -> Result<(), &'static str> {
    err.validate()?;
    if !verify_monitor_query_base_path(base_path).map_err(|_| "unsafe_base_path")? {
        return Err("base_missing");
    }
    let store_dir = ensure_child_dir_safe(base_path, STORE_DIR_NAME)?;
    let mon_root = ensure_child_dir_safe(&store_dir, MONITOR_DIR_NAME)?;
    if let Some((_, existing_meta)) =
        find_exact_child_safe(&mon_root, MONITOR_PREFLIGHT_ERROR_FILE)?
        && !existing_meta.is_file()
    {
        return Err("not_a_file");
    }

    let mut bytes = serde_json::to_vec(err).map_err(|_| "serialize_failed")?;
    bytes.push(b'\n');
    if bytes.len() as u64 > MAX_PREFLIGHT_ERROR_BYTES {
        return Err("preflight_error_too_large");
    }

    let tmp_path = unique_temp_path(&mon_root, MONITOR_PREFLIGHT_ERROR_FILE);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .map_err(|_| "io_error")?;
    let write_res = file.write_all(&bytes).and_then(|()| file.flush());
    drop(file);
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
        return Err("io_error");
    }

    let target = mon_root.join(MONITOR_PREFLIGHT_ERROR_FILE);
    match fs::rename(&tmp_path, &target) {
        Ok(()) => Ok(()),
        Err(_) => {
            let _ = fs::remove_file(&tmp_path);
            Err("rename_conflict")
        }
    }
}

fn unique_temp_path(dir: &Path, label: &str) -> PathBuf {
    let seq = MON_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    dir.join(format!("{MONITOR_TEMP_PREFIX}{label}.{pid}.{seq}"))
}

/// Exclusive Windows `alive.lock` guard held for the lifetime of `start_job`.
/// Closes the file handle first on drop, then best-effort removes its own lock file.
pub struct AliveLockGuard {
    file: Option<File>,
    path: PathBuf,
}

impl AliveLockGuard {
    pub fn acquire(base_path: &Path, run_id: &RunId) -> Result<Self, &'static str> {
        let run_dir = ensure_run_monitor_dir(base_path, run_id)?;
        Self::acquire_in_dir(&run_dir)
    }

    fn acquire_in_dir(run_dir: &Path) -> Result<Self, &'static str> {
        if let Some((_, existing_meta)) = find_exact_child_safe(run_dir, MONITOR_ALIVE_LOCK_FILE)?
            && !existing_meta.is_file()
        {
            return Err("not_a_file");
        }
        let lock_path = run_dir.join(MONITOR_ALIVE_LOCK_FILE);

        #[cfg(windows)]
        let file = {
            use std::os::windows::fs::OpenOptionsExt;
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .share_mode(0)
                .open(&lock_path)
                .map_err(|_| "lock_acquire_failed")?
        };
        #[cfg(not(windows))]
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|_| "lock_acquire_failed")?;

        Ok(Self {
            file: Some(file),
            path: lock_path,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for AliveLockGuard {
    fn drop(&mut self) {
        let _ = self.file.take();
        let _ = fs::remove_file(&self.path);
    }
}

/// Hook for publishing `MonitorLive` snapshots (allows offline fault injection in tests).
pub type LivePublishFn = Box<dyn Fn(&MonitorLive) -> Result<(), &'static str> + Send + 'static>;

/// Pure line-to-event parser injected by an L2 adapter (e.g. `parse_agy_live_event` in `live.rs`).
pub type LiveLineParserFn = fn(&[u8]) -> Option<ParsedMonitorEvent>;

/// Optional lifecycle hooks executed exclusively on the detached monitor background thread.
/// Intended for deterministic barrier-based tests without adding waits to formal execution.
#[derive(Default)]
pub struct MonitorSessionHooks {
    pub before_init: Option<Box<dyn FnOnce() + Send + 'static>>,
    pub before_lock: Option<Box<dyn FnOnce() + Send + 'static>>,
    pub after_lock: Option<Box<dyn FnOnce() + Send + 'static>>,
    pub before_initial_live: Option<Box<dyn FnOnce() + Send + 'static>>,
    pub on_active: Option<Box<dyn FnOnce() + Send + 'static>>,
    pub on_exit: Option<Box<dyn FnOnce() + Send + 'static>>,
}

/// Cloneable test/observer handle for waiting on detached background worker completion
/// strictly outside formal dispatch paths.
#[derive(Clone)]
pub struct MonitorCompletionHandle {
    signal: Arc<(Mutex<bool>, Condvar)>,
}

impl MonitorCompletionHandle {
    pub fn is_finished(&self) -> bool {
        let (lock, _) = &*self.signal;
        lock.lock().map_or(true, |g| *g)
    }

    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        let (lock, cv) = &*self.signal;
        let Ok(mut guard) = lock.lock() else {
            return true;
        };
        let deadline = Instant::now() + timeout;
        while !*guard {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return *guard;
            }
            let Ok((next_guard, _)) = cv.wait_timeout(guard, remaining) else {
                return true;
            };
            guard = next_guard;
        }
        true
    }
}

pub struct MonitorSessionConfig {
    pub queue_capacity: usize,
    pub throttle_interval: Duration,
    pub publisher: Option<LivePublishFn>,
    pub line_parser: Option<LiveLineParserFn>,
}

impl Default for MonitorSessionConfig {
    fn default() -> Self {
        Self {
            queue_capacity: DEFAULT_MONITOR_QUEUE_CAPACITY,
            throttle_interval: LIVE_THROTTLE_INTERVAL,
            publisher: None,
            line_parser: None,
        }
    }
}

#[derive(Debug)]
enum MonitorMsg {
    RawLine {
        bytes: Vec<u8>,
        captured_at: Timestamp,
    },
    OversizedLine {
        captured_at: Timestamp,
    },
    Event(NormalizedMonitorEvent),
    Stage(MonitorStage, Timestamp),
    Finish(MonitorStage, Timestamp),
}

struct MonitorControl {
    dropped: AtomicU64,
    stage_code: AtomicU8,
    finished: AtomicBool,
    terminal_stage: AtomicU8,
    terminal_unix_secs: AtomicU64,
    stage_unix_secs: [AtomicU64; 8],
}

impl MonitorControl {
    fn new(started_unix_secs: u64) -> Self {
        let stage_unix_secs = [
            AtomicU64::new(0),
            AtomicU64::new(started_unix_secs),
            AtomicU64::new(0),
            AtomicU64::new(0),
            AtomicU64::new(0),
            AtomicU64::new(0),
            AtomicU64::new(0),
            AtomicU64::new(0),
        ];
        Self {
            dropped: AtomicU64::new(0),
            stage_code: AtomicU8::new(MonitorStage::Starting.to_code()),
            finished: AtomicBool::new(false),
            terminal_stage: AtomicU8::new(0),
            terminal_unix_secs: AtomicU64::new(0),
            stage_unix_secs,
        }
    }

    fn is_finished(&self) -> bool {
        self.finished.load(Ordering::SeqCst)
    }

    fn is_terminal(&self) -> bool {
        self.is_finished()
            || MonitorStage::from_code(self.stage_code.load(Ordering::Acquire))
                .is_some_and(MonitorStage::is_terminal)
    }

    fn dropped_count(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    fn record_dropped(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }

    fn update_stage_atomic(&self, next: MonitorStage, at_unix_secs: u64) -> bool {
        let next_code = next.to_code();
        if let Some(slot) = self.stage_unix_secs.get(usize::from(next_code)) {
            let _ = slot.compare_exchange(0, at_unix_secs, Ordering::Release, Ordering::Relaxed);
        }
        let mut current = self.stage_code.load(Ordering::Acquire);
        loop {
            if let Some(cur_stage) = MonitorStage::from_code(current)
                && (cur_stage.is_terminal() || next.rank() < cur_stage.rank() || next == cur_stage)
            {
                return false;
            }
            match self.stage_code.compare_exchange_weak(
                current,
                next_code,
                Ordering::SeqCst,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    fn mark_finished(&self, terminal: MonitorStage, at_unix_secs: u64) {
        let stage = if terminal.is_terminal() {
            terminal
        } else {
            MonitorStage::FinishedFailure
        };
        let _ = self.terminal_unix_secs.compare_exchange(
            0,
            at_unix_secs,
            Ordering::Release,
            Ordering::Relaxed,
        );
        let _ = self.terminal_stage.compare_exchange(
            0,
            stage.to_code(),
            Ordering::Release,
            Ordering::Relaxed,
        );
        let _ = self.update_stage_atomic(stage, at_unix_secs);
        self.finished.store(true, Ordering::SeqCst);
    }

    fn current_stage_and_ts(&self, fallback: &Timestamp) -> Option<(MonitorStage, Timestamp)> {
        let code = self.stage_code.load(Ordering::SeqCst);
        let stage = MonitorStage::from_code(code)?;
        let secs = self
            .stage_unix_secs
            .get(usize::from(code))
            .map_or(0, |s| s.load(Ordering::Acquire));
        let ts = if secs > 0 {
            format_utc_rfc3339(secs).unwrap_or_else(|_| fallback.clone())
        } else {
            fallback.clone()
        };
        Some((stage, ts))
    }

    fn terminal_stage_and_ts(&self, fallback: &Timestamp) -> (MonitorStage, Timestamp) {
        let code = self.terminal_stage.load(Ordering::Acquire);
        let stage = MonitorStage::from_code(code)
            .filter(|s| s.is_terminal())
            .or_else(|| {
                MonitorStage::from_code(self.stage_code.load(Ordering::Acquire))
                    .filter(|s| s.is_terminal())
            })
            .unwrap_or(MonitorStage::FinishedFailure);
        let secs = self.terminal_unix_secs.load(Ordering::Acquire);
        let ts = if secs > 0 {
            format_utc_rfc3339(secs).unwrap_or_else(|_| fallback.clone())
        } else {
            fallback.clone()
        };
        (stage, ts)
    }
}

fn timestamp_to_unix_secs_or_now(ts: &Timestamp) -> u64 {
    parse_rfc3339_unix_secs(ts.as_str())
        .and_then(|s| u64::try_from(s).ok())
        .unwrap_or_else(|| current_utc_unix_secs().unwrap_or(0))
}

/// Cloneable, strictly non-blocking handle for feeding live stream lines or stage updates.
/// Every method uses bounded in-memory work, atomics, and `try_send`; it never performs disk I/O
/// or waits on locks or background threads.
#[derive(Clone)]
pub struct MonitorLiveSink {
    tx: SyncSender<MonitorMsg>,
    control: Arc<MonitorControl>,
}

impl MonitorLiveSink {
    pub fn try_send_line(&self, line: Vec<u8>) {
        self.try_send_line_at(line, current_utc_timestamp());
    }

    pub fn try_send_line_at(&self, line: Vec<u8>, captured_at: Timestamp) {
        if self.control.is_terminal() {
            return;
        }
        match self.tx.try_send(MonitorMsg::RawLine {
            bytes: line,
            captured_at,
        }) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.control.record_dropped();
            }
        }
    }

    pub fn try_send_oversized_heartbeat(&self) {
        self.try_send_oversized_heartbeat_at(current_utc_timestamp());
    }

    pub fn try_send_oversized_heartbeat_at(&self, captured_at: Timestamp) {
        if self.control.is_terminal() {
            return;
        }
        match self.tx.try_send(MonitorMsg::OversizedLine { captured_at }) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.control.record_dropped();
            }
        }
    }

    pub fn try_send_event(&self, event: NormalizedMonitorEvent) {
        if self.control.is_terminal() {
            return;
        }
        match self.tx.try_send(MonitorMsg::Event(event)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.control.record_dropped();
            }
        }
    }

    pub fn try_advance_stage(&self, stage: MonitorStage) {
        self.try_advance_stage_at(stage, current_utc_timestamp());
    }

    pub fn try_advance_stage_at(&self, stage: MonitorStage, at: Timestamp) {
        if stage.is_terminal() || self.control.is_finished() {
            return;
        }
        let secs = timestamp_to_unix_secs_or_now(&at);
        if !self.control.update_stage_atomic(stage, secs) {
            return;
        }
        let _ = self.tx.try_send(MonitorMsg::Stage(stage, at));
    }

    pub fn dropped_count(&self) -> u64 {
        self.control.dropped_count()
    }
}

/// Active per-run sidecar observation session owned by `start_job`.
///
/// Strictly isolates all monitor filesystem I/O (path validation, `alive.lock` acquisition and
/// cleanup, `meta.json`, and `live.json`) onto a detached background thread. Caller methods
/// (`start*`, `advance_stage`, `finish`, `Drop`) only perform bounded in-memory work, atomic
/// updates, and `try_send` — never waiting on disk I/O, locks, thread exit, or grace timers.
pub struct MonitorSession {
    sink: MonitorLiveSink,
    completion: MonitorCompletionHandle,
    finished_sent: bool,
}

impl MonitorSession {
    pub fn start(
        base_path: &Path,
        meta: MonitorMeta,
        line_parser: Option<LiveLineParserFn>,
    ) -> Option<Self> {
        let cfg = MonitorSessionConfig {
            line_parser,
            ..MonitorSessionConfig::default()
        };
        Self::start_with_config(base_path, meta, cfg)
    }

    pub fn start_with_config(
        base_path: &Path,
        meta: MonitorMeta,
        config: MonitorSessionConfig,
    ) -> Option<Self> {
        Self::start_with_hooks(base_path, meta, config, MonitorSessionHooks::default())
    }

    pub fn start_with_hooks(
        base_path: &Path,
        meta: MonitorMeta,
        config: MonitorSessionConfig,
        hooks: MonitorSessionHooks,
    ) -> Option<Self> {
        let base_buf = base_path.to_path_buf();
        let started_unix_secs = timestamp_to_unix_secs_or_now(&meta.started_at);
        let capacity = config.queue_capacity.max(1);
        let (tx, rx) = mpsc::sync_channel::<MonitorMsg>(capacity);
        let control = Arc::new(MonitorControl::new(started_unix_secs));
        let signal = Arc::new((Mutex::new(false), Condvar::new()));

        let worker_control = Arc::clone(&control);
        let worker_signal = Arc::clone(&signal);
        let throttle = config.throttle_interval;
        let line_parser = config.line_parser;
        let custom_publisher = config.publisher;

        let spawn_res = thread::Builder::new()
            .name("pairtern-monitor".to_string())
            .spawn(move || {
                let mut hooks = hooks;
                let on_exit = hooks.on_exit.take();
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_monitor_worker(
                        base_buf,
                        meta,
                        rx,
                        capacity,
                        worker_control,
                        throttle,
                        line_parser,
                        custom_publisher,
                        hooks,
                    );
                }));
                if let Some(cb) = on_exit {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(cb));
                }
                let (lock, cv) = &*worker_signal;
                if let Ok(mut done) = lock.lock() {
                    *done = true;
                    cv.notify_all();
                }
            });

        if spawn_res.is_err() {
            let (lock, cv) = &*signal;
            if let Ok(mut done) = lock.lock() {
                *done = true;
                cv.notify_all();
            }
        }

        Some(Self {
            sink: MonitorLiveSink { tx, control },
            completion: MonitorCompletionHandle { signal },
            finished_sent: false,
        })
    }

    pub fn sink(&self) -> MonitorLiveSink {
        self.sink.clone()
    }

    pub fn completion_handle(&self) -> MonitorCompletionHandle {
        self.completion.clone()
    }

    pub fn advance_stage(&self, stage: MonitorStage) {
        self.sink.try_advance_stage(stage);
    }

    pub fn advance_stage_at(&self, stage: MonitorStage, at: Timestamp) {
        self.sink.try_advance_stage_at(stage, at);
    }

    pub fn dropped_count(&self) -> u64 {
        self.sink.dropped_count()
    }

    /// Signals terminal completion non-blockingly via atomics + `try_send`.
    /// Never waits on disk I/O, lock release, thread exit, or grace timeouts.
    pub fn finish(&mut self, terminal_stage: MonitorStage) {
        self.finish_at(terminal_stage, current_utc_timestamp());
    }

    pub fn finish_at(&mut self, terminal_stage: MonitorStage, at: Timestamp) {
        if self.finished_sent {
            return;
        }
        let stage = if terminal_stage.is_terminal() {
            terminal_stage
        } else {
            MonitorStage::FinishedFailure
        };
        self.finished_sent = true;
        let secs = timestamp_to_unix_secs_or_now(&at);
        self.sink.control.mark_finished(stage, secs);
        let _ = self.sink.tx.try_send(MonitorMsg::Finish(stage, at));
    }
}

impl Drop for MonitorSession {
    fn drop(&mut self) {
        if !self.finished_sent {
            self.finish(MonitorStage::FinishedFailure);
        }
    }
}

fn apply_msg_in_memory(
    msg: MonitorMsg,
    agg: &mut MonitorAggregator,
    line_parser: Option<LiveLineParserFn>,
) -> Option<(MonitorStage, Timestamp)> {
    match msg {
        MonitorMsg::RawLine { bytes, captured_at } => {
            if let Some(parser) = line_parser
                && let Some(parsed) = parser(&bytes)
            {
                agg.record_event(parsed.into_normalized(captured_at));
            }
            None
        }
        MonitorMsg::OversizedLine { captured_at } => {
            agg.record_event(NormalizedMonitorEvent::new(
                captured_at,
                MonitorEventKind::Heartbeat,
                "Oversized output line heartbeat",
                None,
            ));
            None
        }
        MonitorMsg::Event(ev) => {
            agg.record_event(ev);
            None
        }
        MonitorMsg::Stage(stage, ts) => {
            let _ = agg.advance_stage(stage, ts);
            None
        }
        MonitorMsg::Finish(stage, ts) => Some((stage, ts)),
    }
}

fn drain_pending_in_memory(
    rx: &mpsc::Receiver<MonitorMsg>,
    agg: &mut MonitorAggregator,
    line_parser: Option<LiveLineParserFn>,
    max_items: usize,
) -> Option<(MonitorStage, Timestamp)> {
    let mut terminal = None;
    for _ in 0..max_items.saturating_add(4) {
        match rx.try_recv() {
            Ok(msg) => {
                if let Some(term) = apply_msg_in_memory(msg, agg, line_parser) {
                    terminal = Some(term);
                    break;
                }
            }
            Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
        }
    }
    terminal
}

#[allow(clippy::too_many_arguments)]
fn run_monitor_worker(
    base_path: PathBuf,
    meta: MonitorMeta,
    rx: mpsc::Receiver<MonitorMsg>,
    queue_capacity: usize,
    control: Arc<MonitorControl>,
    throttle: Duration,
    line_parser: Option<LiveLineParserFn>,
    custom_publisher: Option<LivePublishFn>,
    mut hooks: MonitorSessionHooks,
) {
    // Recheck cancellation before doing any filesystem work.
    if control.is_finished() {
        return;
    }
    if let Some(cb) = hooks.before_init.take() {
        cb();
    }
    if control.is_finished() {
        return;
    }

    let run_id = meta.run_id.clone();
    let started_at = meta.started_at.clone();

    let run_dir = ensure_run_monitor_dir(&base_path, &run_id).ok();
    if control.is_finished() {
        return;
    }
    if run_dir.is_none() && custom_publisher.is_none() {
        return;
    }

    if let Some(cb) = hooks.before_lock.take() {
        cb();
    }
    if control.is_finished() {
        return;
    }

    // Background thread exclusively acquires and owns its own `alive.lock` handle.
    let alive_lock = run_dir
        .as_deref()
        .and_then(|dir| AliveLockGuard::acquire_in_dir(dir).ok());

    if let Some(cb) = hooks.after_lock.take() {
        cb();
    }
    if control.is_finished() {
        // Immediately release and remove our newly acquired handle without writing late activity.
        drop(alive_lock);
        return;
    }

    if let Some(dir) = run_dir.as_deref() {
        let _ = write_monitor_meta_once_in_dir(dir, &meta);
    }

    if let Some(cb) = hooks.before_initial_live.take() {
        cb();
    }
    if control.is_finished() {
        drop(alive_lock);
        return;
    }

    let publisher: LivePublishFn = match custom_publisher {
        Some(custom) => custom,
        None => {
            let Some(dir) = run_dir else {
                drop(alive_lock);
                return;
            };
            Box::new(move |live| write_live_atomic_in_dir(&dir, live))
        }
    };

    let mut agg = MonitorAggregator::new(run_id, started_at.clone());
    if let Some((stage, ts)) = control.current_stage_and_ts(&started_at)
        && !stage.is_terminal()
        && stage.rank() > agg.stage().rank()
    {
        let _ = agg.advance_stage(stage, ts);
    }
    if control.is_finished() {
        drop(alive_lock);
        return;
    }

    // Session is now initialized and active.
    if let Some(cb) = hooks.on_active.take() {
        cb();
    }
    let _ = publisher(&agg.snapshot_live());
    let mut last_publish = Instant::now();
    let mut dirty = false;

    loop {
        if control.is_finished() {
            let queued_term = drain_pending_in_memory(&rx, &mut agg, line_parser, queue_capacity);
            agg.set_dropped_events(control.dropped_count());
            let (term_stage, term_ts) =
                queued_term.unwrap_or_else(|| control.terminal_stage_and_ts(&started_at));
            let _ = agg.advance_stage(term_stage, term_ts);
            let _ = publisher(&agg.snapshot_live());
            break;
        }

        let recv_result = if dirty {
            let wait = throttle.saturating_sub(last_publish.elapsed());
            rx.recv_timeout(wait)
        } else {
            rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        };

        match recv_result {
            Ok(MonitorMsg::RawLine { bytes, captured_at }) => {
                if let Some(parser) = line_parser
                    && let Some(parsed) = parser(&bytes)
                {
                    agg.record_event(parsed.into_normalized(captured_at));
                    dirty = true;
                }
            }
            Ok(MonitorMsg::OversizedLine { captured_at }) => {
                agg.record_event(NormalizedMonitorEvent::new(
                    captured_at,
                    MonitorEventKind::Heartbeat,
                    "Oversized output line heartbeat",
                    None,
                ));
                dirty = true;
            }
            Ok(MonitorMsg::Event(ev)) => {
                agg.record_event(ev);
                dirty = true;
            }
            Ok(MonitorMsg::Stage(stage, ts)) => {
                if agg.advance_stage(stage, ts) && !control.is_finished() {
                    agg.set_dropped_events(control.dropped_count());
                    let _ = publisher(&agg.snapshot_live());
                    last_publish = Instant::now();
                    dirty = false;
                }
            }
            Ok(MonitorMsg::Finish(stage, ts)) => {
                agg.set_dropped_events(control.dropped_count());
                let _ = agg.advance_stage(stage, ts);
                let _ = publisher(&agg.snapshot_live());
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if control.is_finished() {
                    continue;
                }
                if let Some((atomic_stage, atomic_ts)) = control.current_stage_and_ts(&started_at)
                    && !atomic_stage.is_terminal()
                    && atomic_stage.rank() > agg.stage().rank()
                {
                    let _ = agg.advance_stage(atomic_stage, atomic_ts);
                    dirty = true;
                }
                if dirty {
                    agg.set_dropped_events(control.dropped_count());
                    let _ = publisher(&agg.snapshot_live());
                    last_publish = Instant::now();
                    dirty = false;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                agg.set_dropped_events(control.dropped_count());
                if control.is_finished() {
                    let (term_stage, term_ts) = control.terminal_stage_and_ts(&started_at);
                    let _ = agg.advance_stage(term_stage, term_ts);
                    let _ = publisher(&agg.snapshot_live());
                } else if dirty {
                    let _ = publisher(&agg.snapshot_live());
                }
                break;
            }
        }

        if !control.is_finished() {
            if let Some((atomic_stage, atomic_ts)) = control.current_stage_and_ts(&started_at)
                && !atomic_stage.is_terminal()
                && atomic_stage.rank() > agg.stage().rank()
                && agg.advance_stage(atomic_stage, atomic_ts)
            {
                agg.set_dropped_events(control.dropped_count());
                let _ = publisher(&agg.snapshot_live());
                last_publish = Instant::now();
                dirty = false;
            } else if dirty && last_publish.elapsed() >= throttle {
                agg.set_dropped_events(control.dropped_count());
                let _ = publisher(&agg.snapshot_live());
                last_publish = Instant::now();
                dirty = false;
            }
        }
    }

    drop(alive_lock);
}
