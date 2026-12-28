use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::protocol::{
    AckRecord, ClaimDeliveryInput, ClaimRecord, CreateRunInput, DeliveryReceipt, DeliveryRecord,
    DeliveryStatus, PROTOCOL_VERSION, ProtocolError, RecordAckInput, RecordDeliveryInput,
    RecordResolutionInput, ResolutionRecord, RunId, RunRecord,
};

pub const STORE_DIR_NAME: &str = ".pairtern";
pub const RUNS_DIR_NAME: &str = "runs";
pub const RUN_FILE: &str = "run.json";
pub const DELIVERY_FILE: &str = "delivery.json";
pub const CLAIM_FILE: &str = "claim.json";
pub const RESOLUTION_FILE: &str = "resolution.json";
pub const ACK_FILE: &str = "ack.json";

const TEMP_FILE_PREFIX: &str = ".pairtern-tmp-";
const MAX_RECORD_BYTES: u64 = 1024 * 1024;

const CANONICAL_FILES: [&str; 5] = [
    RUN_FILE,
    DELIVERY_FILE,
    CLAIM_FILE,
    RESOLUTION_FILE,
    ACK_FILE,
];

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub(crate) enum RecordSlot<T> {
    Missing,
    Present(T),
    Error(String),
}

#[derive(Debug, Clone)]
pub(crate) struct RawRunInspection {
    pub run_key: String,
    pub valid_run_id: Option<RunId>,
    pub run: RecordSlot<RunRecord>,
    pub delivery: RecordSlot<DeliveryRecord>,
    pub claim: RecordSlot<ClaimRecord>,
    pub resolution: RecordSlot<ResolutionRecord>,
    pub ack: RecordSlot<AckRecord>,
    pub directory_errors: Vec<String>,
}

impl RawRunInspection {
    fn with_directory_error(run_key: String, valid_run_id: Option<RunId>, error: String) -> Self {
        Self {
            run_key,
            valid_run_id,
            run: RecordSlot::Missing,
            delivery: RecordSlot::Missing,
            claim: RecordSlot::Missing,
            resolution: RecordSlot::Missing,
            ack: RecordSlot::Missing,
            directory_errors: vec![error],
        }
    }
}

#[derive(Debug)]
enum WriteOutcome {
    Created,
    AlreadyExists,
}

pub fn create_run(base_path: &Path, input: CreateRunInput) -> Result<RunRecord, ProtocolError> {
    let runs_dir = ensure_runs_dir(base_path)?;
    if find_exact_child(&runs_dir, input.run_id.as_str())?.is_some() {
        return Err(ProtocolError::RunAlreadyExists {
            run_id: input.run_id.to_string(),
        });
    }

    let run_dir = runs_dir.join(input.run_id.as_str());
    match fs::create_dir(&run_dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            return Err(ProtocolError::RunAlreadyExists {
                run_id: input.run_id.to_string(),
            });
        }
        Err(err) => return Err(io_err("create run directory", err)),
    }

    let record = RunRecord {
        version: PROTOCOL_VERSION,
        run_id: input.run_id,
        task_id: input.task_id,
        origin_thread_id: input.origin_thread_id,
        input_digest: input.input_digest,
        created_at: input.created_at,
    };

    match write_record_exclusive(&run_dir, RUN_FILE, &record)? {
        WriteOutcome::Created => Ok(record),
        WriteOutcome::AlreadyExists => Err(ProtocolError::RunAlreadyExists {
            run_id: record.run_id.to_string(),
        }),
    }
}

pub fn record_delivery(
    base_path: &Path,
    input: RecordDeliveryInput,
) -> Result<DeliveryReceipt, ProtocolError> {
    let run_dir = resolve_existing_run_dir(base_path, &input.run_id)?;
    let run = load_valid_run(&run_dir, &input.run_id)?;

    let incoming = DeliveryRecord {
        version: PROTOCOL_VERSION,
        run_id: input.run_id,
        task_id: input.task_id,
        origin_thread_id: input.origin_thread_id,
        input_digest: input.input_digest,
        message_id: input.message_id,
        outcome: input.outcome,
        payload_digest: input.payload_digest,
        delivered_at: input.delivered_at,
    };
    incoming.validate_against(&run)?;

    let delivery_exists = has_exact_file(&run_dir, DELIVERY_FILE)?;
    if !delivery_exists
        && (has_exact_file(&run_dir, CLAIM_FILE)?
            || has_exact_file(&run_dir, RESOLUTION_FILE)?
            || has_exact_file(&run_dir, ACK_FILE)?)
    {
        return Err(ProtocolError::InvalidOrder {
            message: "later stage records exist before delivery.json".to_string(),
        });
    }

    match write_record_exclusive(&run_dir, DELIVERY_FILE, &incoming)? {
        WriteOutcome::Created => Ok(DeliveryReceipt {
            record: incoming,
            status: DeliveryStatus::Recorded,
        }),
        WriteOutcome::AlreadyExists => {
            let existing: DeliveryRecord = load_required_record(&run_dir, DELIVERY_FILE)?;
            existing.validate_against(&run)?;
            if existing.message_id != incoming.message_id {
                return Err(ProtocolError::SecondLogicalDelivery {
                    run_id: run.run_id.to_string(),
                    existing_message_id: existing.message_id.to_string(),
                    incoming_message_id: incoming.message_id.to_string(),
                });
            }
            if existing == incoming {
                return Ok(DeliveryReceipt {
                    record: existing,
                    status: DeliveryStatus::DuplicateIdempotent,
                });
            }
            let mut diffs = Vec::new();
            if existing.outcome != incoming.outcome {
                diffs.push("outcome");
            }
            if existing.payload_digest != incoming.payload_digest {
                diffs.push("payload_digest");
            }
            if existing.delivered_at != incoming.delivered_at {
                diffs.push("delivered_at");
            }
            if existing.task_id != incoming.task_id {
                diffs.push("task_id");
            }
            if existing.origin_thread_id != incoming.origin_thread_id {
                diffs.push("origin_thread_id");
            }
            if existing.input_digest != incoming.input_digest {
                diffs.push("input_digest");
            }
            Err(ProtocolError::ConflictingDuplicateDelivery {
                run_id: run.run_id.to_string(),
                message_id: existing.message_id.to_string(),
                reason: format!("conflicting fields: {}", diffs.join(", ")),
            })
        }
    }
}

pub fn claim_delivery(
    base_path: &Path,
    input: ClaimDeliveryInput,
) -> Result<ClaimRecord, ProtocolError> {
    let run_dir = resolve_existing_run_dir(base_path, &input.run_id)?;
    let run = load_valid_run(&run_dir, &input.run_id)?;
    let delivery =
        load_optional_record::<DeliveryRecord>(&run_dir, DELIVERY_FILE)?.ok_or_else(|| {
            ProtocolError::InvalidOrder {
                message: "cannot claim delivery before delivery.json is recorded".to_string(),
            }
        })?;
    delivery.validate_against(&run)?;

    let claim = ClaimRecord {
        version: PROTOCOL_VERSION,
        run_id: input.run_id,
        task_id: input.task_id,
        origin_thread_id: input.origin_thread_id,
        message_id: input.message_id,
        delivery_outcome: input.delivery_outcome,
        payload_digest: input.payload_digest,
        claimed_at: input.claimed_at,
    };
    claim.validate_against(&run, &delivery)?;

    if !has_exact_file(&run_dir, CLAIM_FILE)?
        && (has_exact_file(&run_dir, RESOLUTION_FILE)? || has_exact_file(&run_dir, ACK_FILE)?)
    {
        return Err(ProtocolError::InvalidOrder {
            message: "resolution or ack record exists before claim.json".to_string(),
        });
    }

    match write_record_exclusive(&run_dir, CLAIM_FILE, &claim)? {
        WriteOutcome::Created => Ok(claim),
        WriteOutcome::AlreadyExists => Err(ProtocolError::AlreadyClaimed {
            run_id: claim.run_id.to_string(),
            message_id: claim.message_id.to_string(),
        }),
    }
}

pub fn record_resolution(
    base_path: &Path,
    input: RecordResolutionInput,
) -> Result<ResolutionRecord, ProtocolError> {
    let run_dir = resolve_existing_run_dir(base_path, &input.run_id)?;
    let run = load_valid_run(&run_dir, &input.run_id)?;
    let delivery =
        load_optional_record::<DeliveryRecord>(&run_dir, DELIVERY_FILE)?.ok_or_else(|| {
            ProtocolError::InvalidOrder {
                message: "cannot resolve before delivery.json is recorded".to_string(),
            }
        })?;
    delivery.validate_against(&run)?;
    let claim = load_optional_record::<ClaimRecord>(&run_dir, CLAIM_FILE)?.ok_or_else(|| {
        ProtocolError::InvalidOrder {
            message: "cannot resolve before matching claim.json is recorded".to_string(),
        }
    })?;
    claim.validate_against(&run, &delivery)?;

    let resolution = ResolutionRecord {
        version: PROTOCOL_VERSION,
        run_id: input.run_id,
        task_id: input.task_id,
        origin_thread_id: input.origin_thread_id,
        message_id: input.message_id,
        delivery_outcome: input.delivery_outcome,
        payload_digest: input.payload_digest,
        decision: input.decision,
        reason: input.reason,
        evidence: input.evidence,
        resolved_at: input.resolved_at,
    };
    resolution.validate_against(&run, &delivery, &claim)?;

    if !has_exact_file(&run_dir, RESOLUTION_FILE)? && has_exact_file(&run_dir, ACK_FILE)? {
        return Err(ProtocolError::InvalidOrder {
            message: "ack.json exists before resolution.json".to_string(),
        });
    }

    match write_record_exclusive(&run_dir, RESOLUTION_FILE, &resolution)? {
        WriteOutcome::Created => Ok(resolution),
        WriteOutcome::AlreadyExists => Err(ProtocolError::AlreadyResolved {
            run_id: resolution.run_id.to_string(),
            message_id: resolution.message_id.to_string(),
        }),
    }
}

pub fn record_ack(base_path: &Path, input: RecordAckInput) -> Result<AckRecord, ProtocolError> {
    let run_dir = resolve_existing_run_dir(base_path, &input.run_id)?;
    let run = load_valid_run(&run_dir, &input.run_id)?;
    let delivery =
        load_optional_record::<DeliveryRecord>(&run_dir, DELIVERY_FILE)?.ok_or_else(|| {
            ProtocolError::InvalidOrder {
                message: "cannot record ACK before delivery.json is recorded".to_string(),
            }
        })?;
    delivery.validate_against(&run)?;
    let claim = load_optional_record::<ClaimRecord>(&run_dir, CLAIM_FILE)?.ok_or_else(|| {
        ProtocolError::InvalidOrder {
            message: "cannot record ACK before claim.json is recorded".to_string(),
        }
    })?;
    claim.validate_against(&run, &delivery)?;
    let resolution = load_optional_record::<ResolutionRecord>(&run_dir, RESOLUTION_FILE)?
        .ok_or_else(|| ProtocolError::InvalidOrder {
            message: "cannot record ACK before resolution.json is persisted".to_string(),
        })?;
    resolution.validate_against(&run, &delivery, &claim)?;

    let ack = AckRecord {
        version: PROTOCOL_VERSION,
        run_id: input.run_id,
        task_id: input.task_id,
        origin_thread_id: input.origin_thread_id,
        message_id: input.message_id,
        payload_digest: input.payload_digest,
        resolution_decision: input.resolution_decision,
        resolved_at: input.resolved_at,
        acknowledged_at: input.acknowledged_at,
    };
    ack.validate_against(&run, &delivery, &claim, &resolution)?;

    match write_record_exclusive(&run_dir, ACK_FILE, &ack)? {
        WriteOutcome::Created => Ok(ack),
        WriteOutcome::AlreadyExists => Err(ProtocolError::AlreadyAcknowledged {
            run_id: ack.run_id.to_string(),
            message_id: ack.message_id.to_string(),
        }),
    }
}

pub(crate) fn inspect_run_by_id(
    base_path: &Path,
    run_id: &RunId,
) -> Result<RawRunInspection, ProtocolError> {
    let runs_dir = match resolve_existing_runs_dir_readonly(base_path)? {
        Some(dir) => dir,
        None => {
            return Err(ProtocolError::RunNotFound {
                run_id: run_id.to_string(),
            });
        }
    };

    let (run_dir, meta) = match find_exact_child(&runs_dir, run_id.as_str())? {
        Some(found) => found,
        None => {
            return Err(ProtocolError::RunNotFound {
                run_id: run_id.to_string(),
            });
        }
    };

    if !meta.is_dir() {
        return Ok(RawRunInspection::with_directory_error(
            run_id.to_string(),
            Some(run_id.clone()),
            "run entry is not a directory".to_string(),
        ));
    }

    Ok(inspect_existing_run_dir(&run_dir, run_id.clone()))
}

pub(crate) fn list_all_runs(
    base_path: &Path,
) -> Result<Option<Vec<RawRunInspection>>, ProtocolError> {
    let runs_dir = match resolve_existing_runs_dir_readonly(base_path)? {
        Some(dir) => dir,
        None => return Ok(None),
    };

    let read_dir = fs::read_dir(&runs_dir).map_err(|err| io_err("list runs directory", err))?;
    let mut inspections = Vec::new();

    for entry_res in read_dir {
        let entry = match entry_res {
            Ok(entry) => entry,
            Err(err) => {
                inspections.push(RawRunInspection::with_directory_error(
                    "<unreadable-entry>".to_string(),
                    None,
                    format!("failed to read runs directory entry: {err}"),
                ));
                continue;
            }
        };

        let raw_name = entry.file_name();
        let display_name = raw_name.to_string_lossy().into_owned();
        let entry_path = entry.path();

        let meta = match fs::symlink_metadata(&entry_path) {
            Ok(meta) => meta,
            Err(err) => {
                inspections.push(RawRunInspection::with_directory_error(
                    display_name,
                    None,
                    format!("failed to inspect run entry metadata: {err}"),
                ));
                continue;
            }
        };

        if is_reparse_or_symlink(&meta) {
            inspections.push(RawRunInspection::with_directory_error(
                display_name,
                None,
                "entry is a symlink, junction, or reparse point (not followed)".to_string(),
            ));
            continue;
        }

        if !meta.is_dir() {
            inspections.push(RawRunInspection::with_directory_error(
                display_name,
                None,
                "entry in runs directory is not a directory".to_string(),
            ));
            continue;
        }

        let Some(name_str) = raw_name.to_str() else {
            inspections.push(RawRunInspection::with_directory_error(
                display_name,
                None,
                "run directory name is not valid UTF-8".to_string(),
            ));
            continue;
        };

        let run_id = match RunId::new(name_str) {
            Ok(id) => id,
            Err(err) => {
                inspections.push(RawRunInspection::with_directory_error(
                    display_name,
                    None,
                    format!("invalid run directory name: {err}"),
                ));
                continue;
            }
        };

        inspections.push(inspect_existing_run_dir(&entry_path, run_id));
    }

    inspections.sort_by(|a, b| a.run_key.cmp(&b.run_key));
    Ok(Some(inspections))
}

fn inspect_existing_run_dir(run_dir: &Path, run_id: RunId) -> RawRunInspection {
    let mut inspection = RawRunInspection {
        run_key: run_id.to_string(),
        valid_run_id: Some(run_id),
        run: RecordSlot::Missing,
        delivery: RecordSlot::Missing,
        claim: RecordSlot::Missing,
        resolution: RecordSlot::Missing,
        ack: RecordSlot::Missing,
        directory_errors: Vec::new(),
    };

    let read_dir = match fs::read_dir(run_dir) {
        Ok(rd) => rd,
        Err(err) => {
            inspection
                .directory_errors
                .push(format!("failed to read run directory: {err}"));
            return inspection;
        }
    };

    let mut canonical_paths: [Option<PathBuf>; 5] = [None, None, None, None, None];
    let mut canonical_errors: [Option<String>; 5] = [None, None, None, None, None];

    for entry_res in read_dir {
        let entry = match entry_res {
            Ok(entry) => entry,
            Err(err) => {
                inspection
                    .directory_errors
                    .push(format!("failed to read directory entry: {err}"));
                continue;
            }
        };
        let raw_name = entry.file_name();
        let name_str = raw_name.to_string_lossy().into_owned();
        let entry_path = entry.path();

        let meta = match fs::symlink_metadata(&entry_path) {
            Ok(meta) => meta,
            Err(err) => {
                inspection
                    .directory_errors
                    .push(format!("failed to inspect '{name_str}': {err}"));
                continue;
            }
        };

        if is_reparse_or_symlink(&meta) {
            if let Some(idx) = canonical_index_case_insensitive(&name_str) {
                canonical_errors[idx] = Some(format!(
                    "'{}' is a symlink, junction, or reparse point (not followed)",
                    CANONICAL_FILES[idx]
                ));
            } else {
                inspection.directory_errors.push(format!(
                    "unexpected symlink, junction, or reparse point '{name_str}' (not followed)"
                ));
            }
            continue;
        }

        if name_str.starts_with(TEMP_FILE_PREFIX) && meta.is_file() {
            continue;
        }

        if let Some(idx) = CANONICAL_FILES.iter().position(|&c| c == name_str) {
            if !meta.is_file() {
                canonical_errors[idx] =
                    Some(format!("'{}' is not a regular file", CANONICAL_FILES[idx]));
            } else {
                canonical_paths[idx] = Some(entry_path);
            }
        } else if let Some(idx) = canonical_index_case_insensitive(&name_str) {
            canonical_errors[idx] = Some(format!(
                "case alias '{name_str}' conflicts with canonical '{}'",
                CANONICAL_FILES[idx]
            ));
        } else {
            inspection
                .directory_errors
                .push(format!("unexpected entry '{name_str}' in run directory"));
        }
    }

    inspection.run = load_slot::<RunRecord>(RUN_FILE, &canonical_paths[0], &canonical_errors[0]);
    inspection.delivery =
        load_slot::<DeliveryRecord>(DELIVERY_FILE, &canonical_paths[1], &canonical_errors[1]);
    inspection.claim =
        load_slot::<ClaimRecord>(CLAIM_FILE, &canonical_paths[2], &canonical_errors[2]);
    inspection.resolution =
        load_slot::<ResolutionRecord>(RESOLUTION_FILE, &canonical_paths[3], &canonical_errors[3]);
    inspection.ack = load_slot::<AckRecord>(ACK_FILE, &canonical_paths[4], &canonical_errors[4]);

    inspection
}

fn canonical_index_case_insensitive(name: &str) -> Option<usize> {
    CANONICAL_FILES
        .iter()
        .position(|&c| name.eq_ignore_ascii_case(c))
}

fn load_slot<T: DeserializeOwned>(
    file_name: &str,
    path: &Option<PathBuf>,
    slot_err: &Option<String>,
) -> RecordSlot<T> {
    if let Some(err) = slot_err {
        return RecordSlot::Error(err.clone());
    }
    let Some(path) = path else {
        return RecordSlot::Missing;
    };
    match read_and_parse_record::<T>(path, file_name) {
        Ok(record) => RecordSlot::Present(record),
        Err(err) => RecordSlot::Error(err.to_string()),
    }
}

fn ensure_runs_dir(base_path: &Path) -> Result<PathBuf, ProtocolError> {
    verify_base_dir_exists(base_path)?;
    let store_dir = ensure_child_dir(base_path, STORE_DIR_NAME)?;
    ensure_child_dir(&store_dir, RUNS_DIR_NAME)
}

fn ensure_child_dir(parent: &Path, child_name: &str) -> Result<PathBuf, ProtocolError> {
    if let Some((path, meta)) = find_exact_child(parent, child_name)? {
        if !meta.is_dir() {
            return Err(ProtocolError::UnsafePath {
                path: child_name.to_string(),
                reason: "expected a directory".to_string(),
            });
        }
        return Ok(path);
    }

    let target = parent.join(child_name);
    match fs::create_dir(&target) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(io_err("create directory", err)),
    }

    match find_exact_child(parent, child_name)? {
        Some((path, meta)) if meta.is_dir() => Ok(path),
        Some(_) => Err(ProtocolError::UnsafePath {
            path: child_name.to_string(),
            reason: "expected a directory".to_string(),
        }),
        None => Err(ProtocolError::Io {
            operation: "verify created directory",
            message: format!("directory '{child_name}' disappeared after creation"),
        }),
    }
}

fn resolve_existing_runs_dir_readonly(base_path: &Path) -> Result<Option<PathBuf>, ProtocolError> {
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
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(io_err("inspect base directory", err)),
    }

    let Some((store_dir, store_meta)) = find_exact_child(base_path, STORE_DIR_NAME)? else {
        return Ok(None);
    };
    if !store_meta.is_dir() {
        return Err(ProtocolError::UnsafePath {
            path: STORE_DIR_NAME.to_string(),
            reason: "'.pairtern' is not a directory".to_string(),
        });
    }

    let Some((runs_dir, runs_meta)) = find_exact_child(&store_dir, RUNS_DIR_NAME)? else {
        return Ok(None);
    };
    if !runs_meta.is_dir() {
        return Err(ProtocolError::UnsafePath {
            path: format!("{STORE_DIR_NAME}/{RUNS_DIR_NAME}"),
            reason: "'.pairtern/runs' is not a directory".to_string(),
        });
    }

    Ok(Some(runs_dir))
}

fn resolve_existing_run_dir(base_path: &Path, run_id: &RunId) -> Result<PathBuf, ProtocolError> {
    let runs_dir = match resolve_existing_runs_dir_readonly(base_path)? {
        Some(dir) => dir,
        None => {
            return Err(ProtocolError::RunNotFound {
                run_id: run_id.to_string(),
            });
        }
    };

    let Some((run_dir, meta)) = find_exact_child(&runs_dir, run_id.as_str())? else {
        return Err(ProtocolError::RunNotFound {
            run_id: run_id.to_string(),
        });
    };

    if !meta.is_dir() {
        return Err(ProtocolError::UnsafePath {
            path: run_id.to_string(),
            reason: "run entry is not a directory".to_string(),
        });
    }

    Ok(run_dir)
}

fn verify_base_dir_exists(base_path: &Path) -> Result<(), ProtocolError> {
    let meta = fs::symlink_metadata(base_path).map_err(|err| io_err("inspect base path", err))?;
    if is_reparse_or_symlink(&meta) {
        return Err(ProtocolError::UnsafePath {
            path: base_path.display().to_string(),
            reason: "base path is a symlink, junction, or reparse point".to_string(),
        });
    }
    if !meta.is_dir() {
        return Err(ProtocolError::UnsafePath {
            path: base_path.display().to_string(),
            reason: "base path is not a directory".to_string(),
        });
    }
    Ok(())
}

fn find_exact_child(
    parent: &Path,
    expected: &str,
) -> Result<Option<(PathBuf, fs::Metadata)>, ProtocolError> {
    let read_dir = match fs::read_dir(parent) {
        Ok(rd) => rd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(io_err("read directory", err)),
    };

    let expected_os = OsStr::new(expected);
    let mut exact_match: Option<(PathBuf, fs::Metadata)> = None;

    for entry_res in read_dir {
        let entry = entry_res.map_err(|err| io_err("read directory entry", err))?;
        let name = entry.file_name();
        if name == expected_os {
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)
                .map_err(|err| io_err("inspect directory entry", err))?;
            if is_reparse_or_symlink(&meta) {
                return Err(ProtocolError::UnsafePath {
                    path: expected.to_string(),
                    reason: "symlink, junction, or reparse point is forbidden".to_string(),
                });
            }
            exact_match = Some((path, meta));
        } else if name.to_string_lossy().eq_ignore_ascii_case(expected) {
            return Err(ProtocolError::UnsafePath {
                path: name.to_string_lossy().into_owned(),
                reason: format!("case alias conflicts with canonical name '{expected}'"),
            });
        }
    }

    Ok(exact_match)
}

fn has_exact_file(run_dir: &Path, file_name: &str) -> Result<bool, ProtocolError> {
    match find_exact_child(run_dir, file_name)? {
        Some((_, meta)) => {
            if !meta.is_file() {
                return Err(ProtocolError::UnsafePath {
                    path: file_name.to_string(),
                    reason: "record path is not a regular file".to_string(),
                });
            }
            Ok(true)
        }
        None => Ok(false),
    }
}

fn load_valid_run(run_dir: &Path, expected_run_id: &RunId) -> Result<RunRecord, ProtocolError> {
    let run: RunRecord = load_required_record(run_dir, RUN_FILE)?;
    run.validate(expected_run_id)?;
    Ok(run)
}

fn load_required_record<T: DeserializeOwned>(
    run_dir: &Path,
    file_name: &str,
) -> Result<T, ProtocolError> {
    load_optional_record(run_dir, file_name)?.ok_or_else(|| ProtocolError::CorruptRecord {
        file: file_name.to_string(),
        reason: "required record file is missing".to_string(),
    })
}

fn load_optional_record<T: DeserializeOwned>(
    run_dir: &Path,
    file_name: &str,
) -> Result<Option<T>, ProtocolError> {
    let Some((path, meta)) = find_exact_child(run_dir, file_name)? else {
        return Ok(None);
    };
    if !meta.is_file() {
        return Err(ProtocolError::UnsafePath {
            path: file_name.to_string(),
            reason: "record path is not a regular file".to_string(),
        });
    }
    read_and_parse_record(&path, file_name).map(Some)
}

fn read_and_parse_record<T: DeserializeOwned>(
    path: &Path,
    file_name: &str,
) -> Result<T, ProtocolError> {
    let meta = fs::symlink_metadata(path).map_err(|err| io_err("inspect record file", err))?;
    if is_reparse_or_symlink(&meta) {
        return Err(ProtocolError::UnsafePath {
            path: file_name.to_string(),
            reason: "symlink, junction, or reparse point is forbidden".to_string(),
        });
    }
    if !meta.is_file() {
        return Err(ProtocolError::UnsafePath {
            path: file_name.to_string(),
            reason: "record path is not a regular file".to_string(),
        });
    }
    if meta.len() > MAX_RECORD_BYTES {
        return Err(ProtocolError::CorruptRecord {
            file: file_name.to_string(),
            reason: format!("record exceeds maximum allowed size of {MAX_RECORD_BYTES} bytes"),
        });
    }

    let file = fs::File::open(path).map_err(|err| io_err("open record file", err))?;
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(MAX_RECORD_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|err| io_err("read record file", err))?;

    if buf.len() as u64 > MAX_RECORD_BYTES {
        return Err(ProtocolError::CorruptRecord {
            file: file_name.to_string(),
            reason: format!("record exceeds maximum allowed size of {MAX_RECORD_BYTES} bytes"),
        });
    }

    let text = String::from_utf8(buf).map_err(|_| ProtocolError::CorruptRecord {
        file: file_name.to_string(),
        reason: "file is not valid UTF-8".to_string(),
    })?;

    let trimmed = text.trim_start_matches([' ', '\t', '\r', '\n']);
    if !trimmed.starts_with('{') {
        let reason = if trimmed.is_empty() {
            "truncated or incomplete JSON: expected top-level object".to_string()
        } else {
            "expected top-level JSON object".to_string()
        };
        return Err(ProtocolError::CorruptRecord {
            file: file_name.to_string(),
            reason,
        });
    }

    serde_json::from_str::<T>(&text).map_err(|err| ProtocolError::CorruptRecord {
        file: file_name.to_string(),
        reason: describe_json_error(&err),
    })
}

fn describe_json_error(err: &serde_json::Error) -> String {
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
            if msg.starts_with("unknown field ") {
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

fn write_record_exclusive<T: Serialize>(
    run_dir: &Path,
    file_name: &str,
    record: &T,
) -> Result<WriteOutcome, ProtocolError> {
    let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_name = format!("{TEMP_FILE_PREFIX}{file_name}.{pid}.{seq}");
    let tmp_path = run_dir.join(tmp_name);
    write_record_exclusive_with_temp_path(run_dir, file_name, &tmp_path, record)
}

fn write_record_exclusive_with_temp_path<T: Serialize>(
    run_dir: &Path,
    file_name: &str,
    tmp_path: &Path,
    record: &T,
) -> Result<WriteOutcome, ProtocolError> {
    // Reject case aliases or unsafe reparse points before creating a record.
    let _ = has_exact_file(run_dir, file_name)?;

    let mut bytes = serde_json::to_vec_pretty(record).map_err(|err| ProtocolError::Io {
        operation: "serialize record",
        message: err.to_string(),
    })?;
    bytes.push(b'\n');

    // Only remove tmp_path after create_new succeeds so pre-existing files are never deleted.
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(tmp_path)
        .map_err(|err| io_err("create temporary record file", err))?;

    let write_res = (|| -> io::Result<()> {
        file.write_all(&bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(err) = write_res {
        let _ = fs::remove_file(tmp_path);
        return Err(io_err("write temporary record file", err));
    }

    let target_path = run_dir.join(file_name);
    let link_res = fs::hard_link(tmp_path, &target_path);
    let _ = fs::remove_file(tmp_path);

    match link_res {
        Ok(()) => Ok(WriteOutcome::Created),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(WriteOutcome::AlreadyExists),
        Err(err) => Err(io_err("commit record file", err)),
    }
}

#[cfg(windows)]
fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

#[cfg(not(windows))]
fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

fn io_err(operation: &'static str, err: io::Error) -> ProtocolError {
    ProtocolError::Io {
        operation,
        message: err.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Digest, RunId, TaskId, ThreadId, Timestamp};

    struct ScopedTempDir(PathBuf);

    impl ScopedTempDir {
        fn new(label: &str) -> Self {
            let base = std::env::temp_dir();
            let pid = std::process::id();
            for attempt in 0..1024u64 {
                let dir = base.join(format!("pairtern-storage-unit-{label}-{pid}-{attempt}"));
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
    fn write_record_exclusive_preserves_colliding_temp_file_and_does_not_publish() {
        let tmp_root = ScopedTempDir::new("tmp-collision");
        let tmp_path = tmp_root.path().join(".pairtern-tmp-run.json.colliding");
        let sentinel = b"PRE_EXISTING_TEMP_SENTINEL_BYTES\n";
        fs::write(&tmp_path, sentinel).expect("seed colliding temp file");

        let record = RunRecord {
            version: PROTOCOL_VERSION,
            run_id: RunId::new("run-collision").expect("valid run_id"),
            task_id: TaskId::new("TASK-001").expect("valid task_id"),
            origin_thread_id: ThreadId::new("origin-thread-1").expect("valid thread_id"),
            input_digest: Digest::new("sha256:input001").expect("valid digest"),
            created_at: Timestamp::new("2026-04-01T10:00:00Z").expect("valid timestamp"),
        };

        let err =
            write_record_exclusive_with_temp_path(tmp_root.path(), RUN_FILE, &tmp_path, &record)
                .expect_err("colliding temp file must fail exclusive create");
        assert!(matches!(
            err,
            ProtocolError::Io {
                operation: "create temporary record file",
                ..
            }
        ));

        assert_eq!(
            fs::read(&tmp_path).expect("colliding temp file must still exist"),
            sentinel,
            "pre-existing temp file bytes must be preserved untouched"
        );
        assert!(
            !tmp_root.path().join(RUN_FILE).exists(),
            "target record file must not be published on temp collision"
        );
    }
}
