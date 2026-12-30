//! Bounded Windows linked-worktree execution integrated with existing H4 handoff protocol.
use super::{live, trusted_path};
use crate::{
    Digest, HandoffStartReport, HostError, RunId, compute_sha256_digest,
    development::{self, Job, MAX_ANSWER, MAX_PROMPT, Proposal},
    execution::{CapturedTurn, ExecutionError},
    trusted::{OriginBinding, TransportObservation, VerifiedQueueRequest},
};
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt;
use std::fs::{self, File};
use std::io::Read;
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf, Prefix};

pub const WORKTREE_TASK_SCHEMA: &str = "pairtern.worktree.task.v1";
pub const WORKTREE_SUMMARY_SCHEMA: &str = "pairtern.worktree.summary.v1";
pub const CHECK_UTF8_NONEMPTY_NO_NUL: &str = "changed_files_utf8_nonempty_no_nul";
pub const CHECK_WORKTREE_STABLE: &str = "worktree_snapshot_stable";

const MAX_REQUEST_BYTES: usize = 64 * 1024;
const MIN_TIMEOUT_SECS: u64 = 1;
const MAX_TIMEOUT_SECS: u64 = 2700;
const MAX_ALLOWED_PATHS: usize = 64;
const MAX_ALLOWED_PATH_LEN: usize = 260;
const MAX_WORKTREE_PATH_LEN: usize = 1024;
const MAX_GIT_FILE_BYTES: u64 = 4096;
const MAX_SNAPSHOT_DEPTH: usize = 64;
const MAX_SNAPSHOT_FILES: usize = 4096;
const MAX_SNAPSHOT_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_SNAPSHOT_TOTAL_BYTES: u64 = 128 * 1024 * 1024;
const DUP_KEY_MARKER: &str = "duplicate_json_key";
const MAX_RECORDED_COMMANDS: usize = 16;
const MAX_COMMAND_SUMMARY_BYTES: usize = 160;
const MAX_RESPONSE_EXCERPT_BYTES: usize = 512;

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "con", "prn", "aux", "nul", "clock$", "conin$", "conout$", "com0", "com1", "com2", "com3",
    "com4", "com5", "com6", "com7", "com8", "com9", "lpt0", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5",
    "lpt6", "lpt7", "lpt8", "lpt9",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeRequest {
    pub worktree: String,
    pub prompt: String,
    pub allowed: Vec<String>,
    pub timeout_secs: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWorktreeRequest {
    worktree: String,
    prompt: String,
    allowed: Vec<String>,
    timeout_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreeTaskBinding {
    pub schema: String,
    pub worktree: String,
    pub allowed: Vec<String>,
    pub timeout_secs: u64,
    pub baseline_digest: String,
    pub baseline_files: usize,
    pub prompt: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeSnapshot {
    pub files: BTreeMap<String, String>,
    pub digest: Digest,
    pub git_file_digest: Digest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedWorktree {
    pub canonical_cwd: PathBuf,
    pub canonical_cwd_str: String,
    pub canonical_gitdir: PathBuf,
    pub baseline: WorktreeSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangedFileSummary {
    pub path: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before_sha256: Option<String>,
    pub after_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckSummary {
    pub name: String,
    pub exit_code: i32,
    pub passed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineeringVerificationState {
    FileDeliveryOnly,
    NativeVerificationSucceeded,
    Blocked,
    FailedOrInconclusive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeCommandOutcome {
    pub step_index: u64,
    pub tool: String,
    pub kind: String,
    pub command_summary: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tests_passed: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tests_failed: Option<u64>,
    pub bypass_sandbox_requested: bool,
    pub counted_as_verification: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeCommandCounts {
    pub total: usize,
    pub build: usize,
    pub test: usize,
    pub build_and_test: usize,
    pub other: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub blocked: usize,
    pub inconclusive: usize,
    pub bypass_requested: usize,
    pub omitted: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResponseExcerpt {
    pub untrusted: bool,
    pub text: String,
    pub truncated: bool,
    pub original_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineeringVerificationSummary {
    pub untrusted_native_observation: bool,
    pub independent_proof: bool,
    pub state: EngineeringVerificationState,
    pub reason: String,
    pub observed_build_succeeded: bool,
    pub observed_tests_succeeded: bool,
    pub sandbox_bypass_requested: bool,
    pub commands: NativeCommandCounts,
    pub command_outcomes: Vec<NativeCommandOutcome>,
    pub command_outcomes_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub final_response_excerpt: Option<ResponseExcerpt>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreeDeliverySummary {
    pub schema: String,
    pub worktree: String,
    pub session: String,
    pub model: String,
    pub baseline_digest: String,
    pub after_digest: String,
    pub allowed: Vec<String>,
    pub changes: Vec<ChangedFileSummary>,
    pub checks: Vec<CheckSummary>,
    pub note: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engineering_verification: Option<EngineeringVerificationSummary>,
}

struct NoDupKeysJsonSeed;

impl<'de> DeserializeSeed<'de> for NoDupKeysJsonSeed {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(NoDupKeysJsonVisitor)
    }
}

struct NoDupKeysJsonVisitor;

impl<'de> Visitor<'de> for NoDupKeysJsonVisitor {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value without duplicate object keys")
    }

    fn visit_bool<E>(self, _v: bool) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_i64<E>(self, _v: i64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_u64<E>(self, _v: u64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_f64<E>(self, _v: f64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_str<E>(self, _v: &str) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        while seq.next_element_seed(NoDupKeysJsonSeed)?.is_some() {}
        Ok(())
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut seen = BTreeSet::<String>::new();
        while let Some(key) = map.next_key::<String>()? {
            if !seen.insert(key) {
                return Err(de::Error::custom(DUP_KEY_MARKER));
            }
            map.next_value_seed(NoDupKeysJsonSeed)?;
        }
        Ok(())
    }
}

/// Strictly parses and validates a bounded worktree request from stdin bytes in memory
/// before any environment, filesystem, or live profile access.
pub fn parse_worktree_request(bytes: &[u8]) -> Result<WorktreeRequest, &'static str> {
    if bytes.is_empty() || bytes.len() > MAX_REQUEST_BYTES {
        return Err("invalid_request");
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "invalid_request")?;
    let trimmed = text.trim_start_matches([' ', '\t', '\r', '\n']);
    if !trimmed.starts_with('{') {
        return Err("invalid_request");
    }

    let mut dup_de = serde_json::Deserializer::from_str(text);
    NoDupKeysJsonSeed
        .deserialize(&mut dup_de)
        .map_err(|_| "invalid_request")?;
    dup_de.end().map_err(|_| "invalid_request")?;

    let mut val_de = serde_json::Deserializer::from_str(text);
    let raw = RawWorktreeRequest::deserialize(&mut val_de).map_err(|_| "invalid_request")?;
    val_de.end().map_err(|_| "invalid_request")?;

    if !(MIN_TIMEOUT_SECS..=MAX_TIMEOUT_SECS).contains(&raw.timeout_secs) {
        return Err("invalid_request");
    }
    validate_worktree_path_syntax(&raw.worktree)?;

    if raw.prompt.trim().is_empty()
        || raw.prompt.bytes().any(|b| b == 0)
        || raw.prompt.len() > MAX_PROMPT
    {
        return Err("invalid_request");
    }

    if raw.allowed.is_empty() || raw.allowed.len() > MAX_ALLOWED_PATHS {
        return Err("invalid_request");
    }

    let mut seen_lower = BTreeSet::new();
    let mut canonical_allowed = BTreeSet::new();
    for path in &raw.allowed {
        validate_safe_allowed_path(path)?;
        if !seen_lower.insert(path.to_ascii_lowercase()) {
            return Err("invalid_request");
        }
        canonical_allowed.insert(path.clone());
    }

    let allowed: Vec<String> = canonical_allowed.into_iter().collect();
    let allowed_lower: Vec<String> = allowed.iter().map(|p| p.to_ascii_lowercase()).collect();
    for (i, a) in allowed_lower.iter().enumerate() {
        let prefix = format!("{a}/");
        for b in &allowed_lower[i + 1..] {
            if b.starts_with(&prefix) {
                return Err("invalid_request");
            }
        }
    }

    let req = WorktreeRequest {
        worktree: raw.worktree,
        prompt: raw.prompt,
        allowed,
        timeout_secs: raw.timeout_secs,
    };

    // Preliminary size check so oversized prompts fail early with invalid_request (exit 2).
    let placeholder_digest =
        "sha256:0000000000000000000000000000000000000000000000000000000000000000";
    let preview_task =
        serialize_task_binding(&req.worktree, &req, placeholder_digest, MAX_SNAPSHOT_FILES)?;
    if preview_task.len() > MAX_PROMPT {
        return Err("invalid_request");
    }
    let _ = build_worker_prompt(&req.worktree, &req)?;

    Ok(req)
}

fn validate_worktree_path_syntax(path: &str) -> Result<(), &'static str> {
    if path.is_empty()
        || path.len() > MAX_WORKTREE_PATH_LEN
        || path != path.trim()
        || path.bytes().any(|b| b < 0x20 || b == 0x7F)
        || path
            .chars()
            .any(|c| matches!(c, '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return Err("invalid_request");
    }
    // Reject colons after drive prefix (e.g., NTFS alternate data streams).
    if path.as_bytes().iter().skip(2).any(|&b| b == b':') {
        return Err("invalid_request");
    }
    for raw_seg in path.split(['\\', '/']).skip(1) {
        if raw_seg == "." || raw_seg == ".." {
            return Err("invalid_request");
        }
    }
    let p = Path::new(path);
    let mut comps = p.components();
    match comps.next() {
        Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_)) => {}
        _ => return Err("invalid_request"),
    }
    if !matches!(comps.next(), Some(Component::RootDir)) {
        return Err("invalid_request");
    }
    let mut saw_normal = false;
    for comp in comps {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_str().ok_or("invalid_request")?;
                if s.is_empty() || s.ends_with('.') || s.ends_with(' ') {
                    return Err("invalid_request");
                }
                saw_normal = true;
            }
            _ => return Err("invalid_request"),
        }
    }
    if !saw_normal {
        return Err("invalid_request");
    }
    Ok(())
}

fn validate_safe_allowed_path(path: &str) -> Result<(), &'static str> {
    if path.is_empty()
        || path.len() > MAX_ALLOWED_PATH_LEN
        || path.trim().is_empty()
        || path != path.trim()
        || path.bytes().any(|b| b < 0x20 || b == 0x7F)
        || path.contains('\\')
        || path.contains(':')
        || path.starts_with('/')
        || path.ends_with('/')
        || path
            .chars()
            .any(|c| matches!(c, '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return Err("invalid_request");
    }
    let mut first = true;
    for segment in path.split('/') {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.eq_ignore_ascii_case(".git")
            || segment.ends_with('.')
            || segment.ends_with(' ')
        {
            return Err("invalid_request");
        }
        if first
            && (segment.eq_ignore_ascii_case("target") || segment.eq_ignore_ascii_case(".local"))
        {
            return Err("invalid_request");
        }
        let stem = segment.split('.').next().unwrap_or(segment);
        if WINDOWS_RESERVED_NAMES
            .iter()
            .any(|r| stem.eq_ignore_ascii_case(r))
        {
            return Err("invalid_request");
        }
        first = false;
    }
    Ok(())
}

fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink() || (meta.file_attributes() & 0x400 != 0)
}

fn strip_verbatim_drive(path: PathBuf) -> Result<PathBuf, &'static str> {
    let s = path.to_str().ok_or("worktree_invalid")?;
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'\\'
        {
            return Ok(PathBuf::from(rest));
        }
        return Err("worktree_invalid");
    }
    if s.starts_with(r"\\") {
        return Err("worktree_invalid");
    }
    Ok(path)
}

fn canonicalize_local_dir(path: &Path) -> Result<PathBuf, &'static str> {
    if !live::is_clean_trusted_path(path) {
        return Err("worktree_invalid");
    }
    let meta = fs::symlink_metadata(path).map_err(|_| "worktree_invalid")?;
    if is_reparse_or_symlink(&meta) || !meta.is_dir() {
        return Err("worktree_invalid");
    }
    let canon = strip_verbatim_drive(fs::canonicalize(path).map_err(|_| "worktree_invalid")?)?;
    if !trusted_path(&canon) {
        return Err("worktree_invalid");
    }
    let canon_meta = fs::symlink_metadata(&canon).map_err(|_| "worktree_invalid")?;
    if is_reparse_or_symlink(&canon_meta) || !canon_meta.is_dir() {
        return Err("worktree_invalid");
    }
    Ok(canon)
}

fn normalized_components(path: &Path) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str().to_str()?.to_ascii_lowercase()),
            Component::RootDir => out.push("/".to_string()),
            Component::Normal(seg) => out.push(seg.to_str()?.to_ascii_lowercase()),
            Component::CurDir | Component::ParentDir => return None,
        }
    }
    Some(out)
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    let (Some(ac), Some(bc)) = (normalized_components(a), normalized_components(b)) else {
        return true;
    };
    ac.starts_with(&bc) || bc.starts_with(&ac)
}

fn paths_equal_ci(a: &Path, b: &Path) -> bool {
    match (normalized_components(a), normalized_components(b)) {
        (Some(ac), Some(bc)) => ac == bc,
        _ => false,
    }
}

fn read_bounded_regular_file(
    path: &Path,
    limit: u64,
    err_code: &'static str,
) -> Result<Vec<u8>, &'static str> {
    let meta = fs::symlink_metadata(path).map_err(|_| err_code)?;
    if is_reparse_or_symlink(&meta) || !meta.is_file() || meta.len() > limit {
        return Err(err_code);
    }
    let file = File::open(path).map_err(|_| err_code)?;
    let handle_meta = file.metadata().map_err(|_| err_code)?;
    if is_reparse_or_symlink(&handle_meta) || !handle_meta.is_file() {
        return Err(err_code);
    }
    let mut buf = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut buf)
        .map_err(|_| err_code)?;
    if buf.len() as u64 > limit {
        return Err(err_code);
    }
    Ok(buf)
}

fn verify_worktree_git_file(
    wt_canon: &Path,
    base_canon: &Path,
) -> Result<(PathBuf, Digest), &'static str> {
    let git_file = wt_canon.join(".git");
    let bytes = read_bounded_regular_file(&git_file, MAX_GIT_FILE_BYTES, "worktree_not_linked")?;
    let git_file_digest = compute_sha256_digest(&bytes);

    let text = std::str::from_utf8(&bytes).map_err(|_| "worktree_not_linked")?;
    let line = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(text);
    if line.is_empty() || line.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err("worktree_not_linked");
    }
    let rest = line.strip_prefix("gitdir:").ok_or("worktree_not_linked")?;
    let target_str = rest.trim_start_matches([' ', '\t']);
    if target_str.is_empty() || target_str != target_str.trim_end() {
        return Err("worktree_not_linked");
    }

    let raw_target = PathBuf::from(target_str);
    let resolved = if raw_target.is_absolute() {
        raw_target
    } else {
        wt_canon.join(raw_target)
    };
    let meta = fs::symlink_metadata(&resolved).map_err(|_| "worktree_not_linked")?;
    if is_reparse_or_symlink(&meta) || !meta.is_dir() {
        return Err("worktree_not_linked");
    }
    let gitdir_canon =
        strip_verbatim_drive(fs::canonicalize(&resolved).map_err(|_| "worktree_not_linked")?)?;
    if !trusted_path(&gitdir_canon) {
        return Err("worktree_not_linked");
    }
    if paths_overlap(&gitdir_canon, wt_canon) || paths_overlap(&gitdir_canon, base_canon) {
        return Err("worktree_not_linked");
    }

    // If Git's standard worktree back-pointer exists, verify it points back to this worktree's .git file.
    let back_ptr = gitdir_canon.join("gitdir");
    match fs::symlink_metadata(&back_ptr) {
        Ok(_) => {
            let back_bytes =
                read_bounded_regular_file(&back_ptr, MAX_GIT_FILE_BYTES, "worktree_not_linked")?;
            let back_text = std::str::from_utf8(&back_bytes).map_err(|_| "worktree_not_linked")?;
            let back_line = back_text
                .strip_suffix("\r\n")
                .or_else(|| back_text.strip_suffix('\n'))
                .unwrap_or(back_text);
            if back_line.is_empty() || back_line.bytes().any(|b| b < 0x20 || b == 0x7F) {
                return Err("worktree_not_linked");
            }
            let raw_back = PathBuf::from(back_line);
            let resolved_back = if raw_back.is_absolute() {
                raw_back
            } else {
                gitdir_canon.join(raw_back)
            };
            let back_name = resolved_back
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or("worktree_not_linked")?;
            if !back_name.eq_ignore_ascii_case(".git") {
                return Err("worktree_not_linked");
            }
            let back_parent = resolved_back.parent().ok_or("worktree_not_linked")?;
            let back_parent_canon = strip_verbatim_drive(
                fs::canonicalize(back_parent).map_err(|_| "worktree_not_linked")?,
            )?;
            if !paths_equal_ci(&back_parent_canon, wt_canon) {
                return Err("worktree_not_linked");
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err("worktree_not_linked"),
    }

    Ok((gitdir_canon, git_file_digest))
}

fn collect_snapshot_files(
    wt_canon: &Path,
) -> Result<(BTreeMap<String, String>, Digest), &'static str> {
    let mut files = BTreeMap::new();
    let mut seen_lower = BTreeSet::new();
    let mut total_bytes: u64 = 0;
    let mut stack: Vec<(PathBuf, String, usize)> = vec![(wt_canon.to_path_buf(), String::new(), 0)];
    let mut buf = [0u8; 8192];

    while let Some((dir_path, rel_prefix, depth)) = stack.pop() {
        let mut entries: Vec<(String, PathBuf)> = Vec::new();
        for entry_res in fs::read_dir(&dir_path).map_err(|_| "worktree_snapshot_failed")? {
            let entry = entry_res.map_err(|_| "worktree_snapshot_failed")?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| "worktree_unsafe_path")?;
            if name.is_empty()
                || name == "."
                || name == ".."
                || name.contains('/')
                || name.contains('\\')
                || name.contains(':')
                || name.bytes().any(|b| b < 0x20 || b == 0x7F)
                || name.ends_with('.')
                || name.ends_with(' ')
            {
                return Err("worktree_unsafe_path");
            }
            if depth == 0
                && (name.eq_ignore_ascii_case(".git")
                    || name.eq_ignore_ascii_case("target")
                    || name.eq_ignore_ascii_case(".local"))
            {
                continue;
            }
            if depth > 0 && name.eq_ignore_ascii_case(".git") {
                return Err("worktree_unsafe_path");
            }
            entries.push((name, entry.path()));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        for (name, entry_path) in entries {
            let meta = fs::symlink_metadata(&entry_path).map_err(|_| "worktree_snapshot_failed")?;
            if is_reparse_or_symlink(&meta) {
                return Err("worktree_symlink_rejected");
            }
            let rel = if rel_prefix.is_empty() {
                name
            } else {
                format!("{rel_prefix}/{name}")
            };

            if meta.is_dir() {
                if depth + 1 > MAX_SNAPSHOT_DEPTH {
                    return Err("worktree_limit_exceeded");
                }
                stack.push((entry_path, rel, depth + 1));
            } else if meta.is_file() {
                if files.len() >= MAX_SNAPSHOT_FILES || meta.len() > MAX_SNAPSHOT_FILE_BYTES {
                    return Err("worktree_limit_exceeded");
                }
                let mut file = File::open(&entry_path).map_err(|_| "worktree_snapshot_failed")?;
                let handle_meta = file.metadata().map_err(|_| "worktree_snapshot_failed")?;
                if is_reparse_or_symlink(&handle_meta) || !handle_meta.is_file() {
                    return Err("worktree_symlink_rejected");
                }
                let mut hasher = Sha256::new();
                let mut file_bytes: u64 = 0;
                loop {
                    let n = file
                        .read(&mut buf)
                        .map_err(|_| "worktree_snapshot_failed")?;
                    if n == 0 {
                        break;
                    }
                    file_bytes = file_bytes
                        .checked_add(n as u64)
                        .ok_or("worktree_limit_exceeded")?;
                    total_bytes = total_bytes
                        .checked_add(n as u64)
                        .ok_or("worktree_limit_exceeded")?;
                    if file_bytes > MAX_SNAPSHOT_FILE_BYTES
                        || total_bytes > MAX_SNAPSHOT_TOTAL_BYTES
                    {
                        return Err("worktree_limit_exceeded");
                    }
                    hasher.update(&buf[..n]);
                }
                if !seen_lower.insert(rel.to_ascii_lowercase()) {
                    return Err("worktree_unsafe_path");
                }
                let digest = format!("sha256:{:x}", hasher.finalize());
                files.insert(rel, digest);
            } else {
                return Err("worktree_unsafe_path");
            }
        }
    }

    let mut snap_hasher = Sha256::new();
    snap_hasher.update(b"pairtern.worktree.snapshot.v1\0");
    for (rel, digest) in &files {
        snap_hasher.update(rel.as_bytes());
        snap_hasher.update(b"\0");
        snap_hasher.update(digest.as_bytes());
        snap_hasher.update(b"\n");
    }
    let snap_digest = Digest::new(format!("sha256:{:x}", snap_hasher.finalize()))
        .map_err(|_| "worktree_snapshot_failed")?;

    Ok((files, snap_digest))
}

/// Verifies that `worktree` is an existing linked Git worktree disjoint from `base`
/// with a valid `.git` file `gitdir` pointer, and captures its baseline SHA-256 snapshot
/// including pre-existing dirty and untracked files.
pub fn verify_linked_worktree(
    base: &Path,
    worktree: &Path,
) -> Result<VerifiedWorktree, &'static str> {
    let base_canon = canonicalize_local_dir(base)?;
    let wt_canon = canonicalize_local_dir(worktree)?;
    if paths_overlap(&base_canon, &wt_canon) {
        return Err("worktree_overlap");
    }
    let wt_str = wt_canon.to_str().ok_or("worktree_invalid")?.to_string();
    let (canonical_gitdir, git_file_digest) = verify_worktree_git_file(&wt_canon, &base_canon)?;
    let (files, digest) = collect_snapshot_files(&wt_canon)?;
    Ok(VerifiedWorktree {
        canonical_cwd: wt_canon,
        canonical_cwd_str: wt_str,
        canonical_gitdir,
        baseline: WorktreeSnapshot {
            files,
            digest,
            git_file_digest,
        },
    })
}

fn verify_allowed_paths_in_worktree(
    wt_canon: &Path,
    allowed: &[String],
) -> Result<(), &'static str> {
    for rel in allowed {
        let mut cursor = wt_canon.to_path_buf();
        let segments: Vec<&str> = rel.split('/').collect();
        for (idx, seg) in segments.iter().enumerate() {
            cursor.push(seg);
            match fs::symlink_metadata(&cursor) {
                Ok(meta) => {
                    if is_reparse_or_symlink(&meta) {
                        return Err("worktree_symlink_rejected");
                    }
                    let is_last = idx + 1 == segments.len();
                    if is_last {
                        if !meta.is_file() {
                            return Err("worktree_unsafe_path");
                        }
                    } else if !meta.is_dir() {
                        return Err("worktree_unsafe_path");
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
                Err(_) => return Err("worktree_unsafe_path"),
            }
        }
    }
    Ok(())
}

fn serialize_task_binding(
    canonical_cwd: &str,
    req: &WorktreeRequest,
    baseline_digest: &str,
    baseline_files: usize,
) -> Result<String, &'static str> {
    let binding = WorktreeTaskBinding {
        schema: WORKTREE_TASK_SCHEMA.to_string(),
        worktree: canonical_cwd.to_string(),
        allowed: req.allowed.clone(),
        timeout_secs: req.timeout_secs,
        baseline_digest: baseline_digest.to_string(),
        baseline_files,
        prompt: req.prompt.clone(),
    };
    let text = serde_json::to_string(&binding).map_err(|_| "invalid_request")?;
    if text.len() > MAX_PROMPT {
        return Err("invalid_request");
    }
    Ok(text)
}

pub fn build_canonical_task_prompt(
    verified: &VerifiedWorktree,
    req: &WorktreeRequest,
) -> Result<String, &'static str> {
    serialize_task_binding(
        &verified.canonical_cwd_str,
        req,
        verified.baseline.digest.as_str(),
        verified.baseline.files.len(),
    )
}

pub fn build_worker_prompt(
    canonical_cwd: &str,
    req: &WorktreeRequest,
) -> Result<String, &'static str> {
    let mut text = String::new();
    text.push_str("PairTern bounded worktree task.\n");
    text.push_str("Working directory: ");
    text.push_str(canonical_cwd);
    text.push_str("\nAuthorized relative file paths (modify or create ONLY these exact paths; do not touch any other file, do not delete files, and do not modify .git):\n");
    for path in &req.allowed {
        text.push_str("- ");
        text.push_str(path);
        text.push('\n');
    }
    text.push_str("The host will independently verify file hashes, approved scope, nonempty UTF-8 content without NUL bytes, and snapshot stability after your turn.\n");
    text.push_str("Task:\n");
    text.push_str(&req.prompt);
    if text.len() > MAX_PROMPT {
        return Err("invalid_request");
    }
    Ok(text)
}

fn verify_changed_file_content(
    wt_canon: &Path,
    rel: &str,
    expected_sha256: &str,
) -> Result<(), &'static str> {
    let mut cursor = wt_canon.to_path_buf();
    let segments: Vec<&str> = rel.split('/').collect();
    for (idx, seg) in segments.iter().enumerate() {
        cursor.push(seg);
        let meta = fs::symlink_metadata(&cursor).map_err(|_| "worktree_unstable")?;
        if is_reparse_or_symlink(&meta) {
            return Err("worktree_symlink_rejected");
        }
        let is_last = idx + 1 == segments.len();
        if is_last {
            if !meta.is_file() {
                return Err("worktree_unsafe_path");
            }
        } else if !meta.is_dir() {
            return Err("worktree_unsafe_path");
        }
    }

    let bytes =
        read_bounded_regular_file(&cursor, MAX_SNAPSHOT_FILE_BYTES, "worktree_limit_exceeded")?;
    let actual_sha256 = format!("sha256:{:x}", Sha256::digest(&bytes));
    if actual_sha256 != expected_sha256 {
        return Err("worktree_unstable");
    }
    if bytes.is_empty() || bytes.contains(&0) || std::str::from_utf8(&bytes).is_err() {
        return Err("content_check_failed");
    }
    Ok(())
}

fn extract_total_tokens(ndjson: &str) -> Option<u64> {
    let last = ndjson.lines().last()?;
    let value: serde_json::Value = serde_json::from_str(last).ok()?;
    value
        .get("result")?
        .get("usage")?
        .get("total_tokens")?
        .as_u64()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommandKind {
    Build,
    Test,
    BuildAndTest,
    Other,
    Ambiguous,
}

impl CommandKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Test => "test",
            Self::BuildAndTest => "build_and_test",
            Self::Other => "other",
            Self::Ambiguous => "ambiguous",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutcomeStatus {
    Succeeded,
    Failed,
    Blocked,
    Inconclusive,
    Running,
}

impl OutcomeStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Blocked => "blocked",
            Self::Inconclusive => "inconclusive",
            Self::Running => "running",
        }
    }
}

#[derive(Debug, Default)]
struct StepToolCache {
    tool_name: String,
    call_id: Option<String>,
    command_line: Option<String>,
    command_id: Option<String>,
    bypass_sandbox: bool,
}

#[derive(Debug)]
struct ObservedCommand {
    step_index: u64,
    started_seq: u64,
    tool: &'static str,
    kind: CommandKind,
    command_summary: String,
    status: OutcomeStatus,
    exit_code: Option<i32>,
    tests_passed: Option<u64>,
    tests_failed: Option<u64>,
    bypass_sandbox_requested: bool,
    counted_as_verification: bool,
    detail_code: Option<&'static str>,
    raw_output_for_id_match: Option<String>,
    call_id: Option<String>,
    pending_rustc_test_target: Option<String>,
}

#[derive(Debug, Default)]
struct RustTestSummary {
    saw_summary: bool,
    any_failed: bool,
    total_passed: u64,
    total_failed: u64,
}

fn is_file_mutating_tool(tool_name: &str) -> bool {
    let lower = tool_name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "write_file"
            | "write_to_file"
            | "edit_file"
            | "replace_file_content"
            | "multi_replace_file_content"
            | "create_file"
            | "delete_file"
            | "apply_patch"
            | "patch_file"
            | "update_file"
            | "save_file"
            | "move_file"
            | "rename_file"
    ) || lower.starts_with("write_")
        || lower.starts_with("edit_")
        || lower.starts_with("replace_")
        || lower.starts_with("multi_replace_")
        || lower.starts_with("create_")
        || lower.starts_with("delete_")
        || lower.starts_with("patch_")
        || lower.starts_with("apply_")
}

fn truncate_utf8_with_ellipsis(s: &str, max_bytes: usize) -> (String, bool) {
    if s.len() <= max_bytes {
        return (s.to_string(), false);
    }
    if max_bytes <= 3 {
        return (".".repeat(max_bytes), true);
    }
    let budget = max_bytes - 3;
    let mut end = 0;
    for (idx, ch) in s.char_indices() {
        let next = idx + ch.len_utf8();
        if next > budget {
            break;
        }
        end = next;
    }
    let prefix = s[..end].trim_end();
    (format!("{prefix}..."), true)
}

fn is_secret_keyword(lower: &str) -> bool {
    [
        "secret",
        "token",
        "password",
        "passwd",
        "apikey",
        "api_key",
        "private_key",
        "credential",
        "authorization",
        "access_key",
        "bearer",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

fn is_secret_token(tok: &str) -> bool {
    let stripped = tok.trim_matches(|c: char| {
        matches!(
            c,
            '"' | '\'' | ',' | ';' | ')' | '(' | '[' | ']' | '{' | '}'
        )
    });
    if stripped.is_empty() {
        return false;
    }
    let lower = stripped.to_ascii_lowercase();
    if is_secret_keyword(&lower) {
        return true;
    }
    if [
        "sk-",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "akia",
        "xoxb-",
        "xoxp-",
        "aiza",
        "ya29.",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
    {
        return true;
    }
    if stripped.starts_with("eyJ")
        && stripped.len() >= 20
        && stripped.bytes().filter(|&b| b == b'.').count() == 2
    {
        return true;
    }
    false
}

fn is_secret_label(tok: &str) -> bool {
    let lower = tok
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '(' | '['))
        .to_ascii_lowercase();
    if lower == "bearer" || lower == "basic" {
        return true;
    }
    if lower.ends_with(':') || lower.ends_with('=') {
        let key = lower.trim_end_matches([':', '=']);
        return is_secret_keyword(key);
    }
    false
}

fn redact_and_normalize_text(raw: &str, strip_fenced_blocks: bool) -> (String, bool) {
    let mut had_omitted_code = false;
    let processed = if strip_fenced_blocks {
        let mut out = String::with_capacity(raw.len());
        let mut in_fence: Option<&str> = None;
        for line in raw.lines() {
            let trimmed = line.trim_start();
            if let Some(fence) = in_fence {
                if trimmed.starts_with(fence) {
                    in_fence = None;
                }
                continue;
            }
            if trimmed.starts_with("```") {
                in_fence = Some("```");
                had_omitted_code = true;
                out.push_str(" [CODE_OMITTED] ");
                continue;
            }
            if trimmed.starts_with("~~~") {
                in_fence = Some("~~~");
                had_omitted_code = true;
                out.push_str(" [CODE_OMITTED] ");
                continue;
            }
            out.push_str(line);
            out.push(' ');
        }
        out
    } else {
        raw.to_string()
    };

    let cleaned: String = processed
        .chars()
        .map(|c| {
            if c.is_control() || c == '\t' || c == '\r' || c == '\n' {
                ' '
            } else {
                c
            }
        })
        .collect();

    let mut tokens: Vec<&str> = Vec::new();
    let mut redact_next = false;
    for tok in cleaned.split_whitespace() {
        if redact_next {
            tokens.push("[REDACTED]");
            redact_next = false;
            continue;
        }
        if is_secret_label(tok) {
            tokens.push("[REDACTED]");
            redact_next = true;
            continue;
        }
        if is_secret_token(tok) {
            tokens.push("[REDACTED]");
            continue;
        }
        tokens.push(tok);
    }

    (tokens.join(" "), had_omitted_code)
}

fn build_response_excerpt(raw: &str) -> ResponseExcerpt {
    let original_bytes = raw.len();
    let (sanitized, had_omitted_code) = redact_and_normalize_text(raw, true);
    let (text, length_truncated) =
        truncate_utf8_with_ellipsis(&sanitized, MAX_RESPONSE_EXCERPT_BYTES);
    ResponseExcerpt {
        untrusted: true,
        text,
        truncated: length_truncated || had_omitted_code,
        original_bytes,
    }
}

fn sanitize_command_summary(cmd: &str) -> String {
    let (sanitized, _) = redact_and_normalize_text(cmd, false);
    let (bounded, _) = truncate_utf8_with_ellipsis(&sanitized, MAX_COMMAND_SUMMARY_BYTES);
    bounded
}

fn split_ps_statements(cmd: &str) -> Result<Vec<String>, ()> {
    let chars: Vec<char> = cmd.chars().collect();
    let mut statements = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut brace_depth: usize = 0;
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        if in_single {
            current.push(c);
            if c == '\'' {
                if i + 1 < chars.len() && chars[i + 1] == '\'' {
                    current.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            current.push(c);
            if c == '`' && i + 1 < chars.len() {
                current.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if c == '"' {
                in_double = false;
            }
            i += 1;
            continue;
        }

        match c {
            '\'' => {
                in_single = true;
                current.push(c);
            }
            '"' => {
                in_double = true;
                current.push(c);
            }
            '{' => {
                brace_depth += 1;
                current.push(c);
            }
            '}' => {
                brace_depth = brace_depth.saturating_sub(1);
                current.push(c);
            }
            '|' => {
                // Any unquoted pipe `|` or fallback `||` is treated conservatively as ambiguous.
                return Err(());
            }
            '&' if brace_depth == 0 && i + 1 < chars.len() && chars[i + 1] == '&' => {
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    statements.push(trimmed.to_string());
                }
                current.clear();
                i += 2;
                continue;
            }
            ';' | '\n' | '\r' if brace_depth == 0 => {
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    statements.push(trimmed.to_string());
                }
                current.clear();
            }
            _ => current.push(c),
        }
        i += 1;
    }

    if in_single || in_double || brace_depth != 0 {
        return Err(());
    }
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        statements.push(trimmed.to_string());
    }
    Ok(statements)
}

fn tokenize_ps_command(segment: &str) -> Result<Vec<String>, ()> {
    let chars: Vec<char> = segment.chars().collect();
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        if in_single {
            if c == '\'' {
                if i + 1 < chars.len() && chars[i + 1] == '\'' {
                    current.push('\'');
                    i += 2;
                    continue;
                }
                in_single = false;
            } else {
                current.push(c);
            }
            i += 1;
            continue;
        }
        if in_double {
            if c == '`' && i + 1 < chars.len() {
                current.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if c == '"' {
                in_double = false;
            } else {
                current.push(c);
            }
            i += 1;
            continue;
        }

        match c {
            '\'' => {
                in_single = true;
                in_token = true;
            }
            '"' => {
                in_double = true;
                in_token = true;
            }
            ch if ch.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            _ => {
                current.push(c);
                in_token = true;
            }
        }
        i += 1;
    }

    if in_single || in_double {
        return Err(());
    }
    if in_token {
        tokens.push(current);
    }
    Ok(tokens)
}

fn is_benign_ps_setup(segment: &str) -> bool {
    let lower = segment.trim().to_ascii_lowercase();
    if lower.starts_with("$env:") && lower.contains('=') {
        return true;
    }
    if lower.starts_with("$erroractionpreference") && lower.contains('=') {
        return true;
    }
    let Ok(tokens) = tokenize_ps_command(segment) else {
        return false;
    };
    let Some(first) = tokens.first() else {
        return false;
    };
    matches!(first.to_ascii_lowercase().as_str(), "cd" | "set-location")
}

fn is_ps_exit_guard(segment: &str) -> bool {
    let collapsed: String = segment
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let Some(rest) = collapsed.strip_prefix("if") else {
        return false;
    };
    let Some((cond, body)) = rest.split_once('{') else {
        return false;
    };
    let Some(body) = body.strip_suffix('}') else {
        return false;
    };
    let cond = cond.trim();
    let body = body.trim();
    let is_fail_cond = matches!(
        cond,
        "($lastexitcode -ne 0)" | "(-not $?)" | "(!$?)" | "($? -eq $false)"
    );
    let is_exit_body = body.starts_with("exit ") || body == "exit" || body.starts_with("throw ");
    is_fail_cond && is_exit_body
}

fn unwrap_ps_success_guard(segment: &str) -> Option<&str> {
    let trimmed = segment.trim();
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("if") {
        return None;
    }
    let open_brace = trimmed.find('{')?;
    if !trimmed.ends_with('}') {
        return None;
    }
    let cond_collapsed: String = trimmed[2..open_brace]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let is_ok_cond = matches!(
        cond_collapsed.as_str(),
        "($lastexitcode -eq 0)" | "($?)" | "($? -eq $true)"
    );
    if !is_ok_cond {
        return None;
    }
    let inner = trimmed[open_brace + 1..trimmed.len() - 1].trim();
    if inner.is_empty() { None } else { Some(inner) }
}

fn test_artifact_key(raw: &str, cwd: &Path) -> Option<String> {
    let trimmed = raw.trim().trim_matches(['"', '\'']);
    if trimmed.is_empty() {
        return None;
    }
    let base = trimmed
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    let stem = base.strip_suffix(".exe").unwrap_or(&base);
    if stem.is_empty() {
        return None;
    }
    if matches!(
        stem,
        "cmd" | "powershell" | "pwsh" | "rustc" | "cargo" | "echo" | "exit" | "true" | "false"
    ) {
        return None;
    }
    // Bind the output to the validated init directory, never the host's current directory.
    let path = Path::new(trimmed);
    if !cwd.is_absolute()
        || (!path.is_absolute()
            && (path.has_root() || matches!(path.components().next(), Some(Component::Prefix(_)))))
    {
        return None;
    }
    let full = normalized_components(&cwd.join(path))?;
    let root = normalized_components(cwd)?;
    if !full.starts_with(&root) || full.len() <= root.len() {
        return None;
    }
    let key = full.join("/");
    Some(key.strip_suffix(".exe").unwrap_or(&key).to_string())
}

fn extract_rustc_test_target(args: &[String], cwd: &Path) -> Option<String> {
    let mut i = 0;
    let mut output_arg: Option<&str> = None;
    let mut rs_source: Option<&str> = None;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "-o" {
            if let Some(next) = args.get(i + 1) {
                output_arg = Some(next.as_str());
                i += 2;
                continue;
            }
        } else if let Some(rest) = arg.strip_prefix("-o=") {
            output_arg = Some(rest);
        } else if arg.to_ascii_lowercase().ends_with(".rs") {
            rs_source = Some(arg);
        }
        i += 1;
    }
    if let Some(out) = output_arg {
        return test_artifact_key(out, cwd);
    }
    if let Some(src) = rs_source {
        let base = src.rsplit(['\\', '/']).next().unwrap_or(src);
        let stem = base
            .strip_suffix(".rs")
            .or_else(|| base.strip_suffix(".RS"))
            .unwrap_or(base);
        return test_artifact_key(stem, cwd);
    }
    None
}

fn classify_single_command(
    segment: &str,
    compiled_test_targets: &BTreeSet<String>,
    cwd: &Path,
) -> (CommandKind, Option<String>) {
    let Ok(raw_tokens) = tokenize_ps_command(segment) else {
        return (CommandKind::Ambiguous, None);
    };
    if raw_tokens.is_empty() {
        return (CommandKind::Other, None);
    }

    let mut idx = 0;
    if raw_tokens[idx] == "&" {
        idx += 1;
    }
    if idx >= raw_tokens.len() {
        return (CommandKind::Other, None);
    }

    let exe = &raw_tokens[idx];
    let mut args: Vec<String> = Vec::new();
    for tok in &raw_tokens[idx + 1..] {
        if matches!(tok.as_str(), "2>&1" | "1>&2" | "*>&1") {
            continue;
        }
        // Reject file output redirection that could hide test/build failures.
        if tok.contains('>') {
            return (CommandKind::Ambiguous, None);
        }
        args.push(tok.clone());
    }

    let base = exe
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(exe)
        .to_ascii_lowercase();

    if base == "cargo" || base == "cargo.exe" {
        let mut i = 0;
        if let Some(first) = args.get(i)
            && first.starts_with('+')
        {
            i += 1;
        }
        while i < args.len() {
            let a = args[i].as_str();
            if matches!(
                a,
                "--frozen"
                    | "--locked"
                    | "--offline"
                    | "-q"
                    | "--quiet"
                    | "-v"
                    | "-vv"
                    | "--verbose"
            ) {
                i += 1;
            } else if matches!(a, "--color" | "--manifest-path" | "--config" | "-Z" | "-C") {
                i += 2;
            } else if a.starts_with("--color=")
                || a.starts_with("--manifest-path=")
                || a.starts_with("--config=")
            {
                i += 1;
            } else {
                break;
            }
        }
        let Some(subcmd) = args.get(i).map(|s| s.to_ascii_lowercase()) else {
            return (CommandKind::Other, None);
        };
        let rest = &args[i + 1..];
        let has_info_flag = rest
            .iter()
            .any(|a| matches!(a.as_str(), "--help" | "-h" | "--version" | "-V"));
        if has_info_flag {
            return (CommandKind::Other, None);
        }
        return match subcmd.as_str() {
            "build" | "b" | "check" | "c" => (CommandKind::Build, None),
            "test" | "t" => {
                if rest.iter().any(|a| a == "--list") {
                    (CommandKind::Other, None)
                } else if rest.iter().any(|a| a == "--no-run") {
                    (CommandKind::Build, None)
                } else {
                    (CommandKind::BuildAndTest, None)
                }
            }
            _ => (CommandKind::Other, None),
        };
    }

    if base == "rustc" || base == "rustc.exe" {
        if args.iter().any(|a| {
            matches!(
                a.as_str(),
                "--version" | "-V" | "--help" | "-h" | "--print" | "--explain"
            )
        }) {
            return (CommandKind::Other, None);
        }
        if args.iter().any(|a| a == "--test") {
            let target = extract_rustc_test_target(&args, cwd);
            return (CommandKind::Build, target);
        }
        if args.iter().any(|a| a.to_ascii_lowercase().ends_with(".rs")) {
            return (CommandKind::Build, None);
        }
        return (CommandKind::Other, None);
    }

    // A bare executable name uses PATH and does not identify a worktree file.
    if (exe.contains('\\') || exe.contains('/'))
        && let Some(key) = test_artifact_key(exe, cwd)
        && compiled_test_targets.contains(&key)
    {
        if args
            .iter()
            .any(|a| matches!(a.as_str(), "--help" | "-h" | "--list"))
        {
            return (CommandKind::Other, None);
        }
        return (CommandKind::Test, None);
    }

    (CommandKind::Other, None)
}

fn classify_command_line(
    cmd: &str,
    compiled_test_targets: &BTreeSet<String>,
    cwd: &Path,
) -> (CommandKind, Option<String>) {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return (CommandKind::Ambiguous, None);
    }
    let Ok(statements) = split_ps_statements(trimmed) else {
        return (CommandKind::Ambiguous, None);
    };
    if statements.is_empty() {
        return (CommandKind::Ambiguous, None);
    }

    let mut provisional_targets = compiled_test_targets.clone();
    let mut saw_build = false;
    let mut saw_test = false;
    let mut saw_other = false;
    let mut saw_ambiguous = false;
    let mut non_setup_count = 0usize;
    let mut produced_target: Option<String> = None;

    for stmt in &statements {
        if non_setup_count == 0 && is_benign_ps_setup(stmt) {
            continue;
        }
        if is_ps_exit_guard(stmt) {
            continue;
        }
        let target_stmt = unwrap_ps_success_guard(stmt).unwrap_or(stmt.as_str());
        non_setup_count += 1;
        let (kind, target) = classify_single_command(target_stmt, &provisional_targets, cwd);
        if let Some(t) = target {
            provisional_targets.insert(t.clone());
            produced_target = Some(t);
        }
        match kind {
            CommandKind::Build => saw_build = true,
            CommandKind::Test => saw_test = true,
            CommandKind::BuildAndTest => {
                saw_build = true;
                saw_test = true;
            }
            CommandKind::Other => saw_other = true,
            CommandKind::Ambiguous => saw_ambiguous = true,
        }
    }

    if saw_ambiguous {
        return (CommandKind::Ambiguous, None);
    }
    if non_setup_count == 0 {
        return (CommandKind::Other, None);
    }
    if non_setup_count > 1 && saw_other {
        return (CommandKind::Ambiguous, None);
    }
    match (saw_build, saw_test, saw_other) {
        (true, true, false) => (CommandKind::BuildAndTest, produced_target),
        (true, false, false) => (CommandKind::Build, produced_target),
        (false, true, false) => (CommandKind::Test, produced_target),
        (false, false, true) => (CommandKind::Other, None),
        _ => (CommandKind::Ambiguous, None),
    }
}

fn split_command_output(output: &str) -> (&str, &str) {
    for marker in [
        "\r\nCommand output:\r\n",
        "\nCommand output:\n",
        "\nCommand output:\r\n",
        "\r\nCommand output:\n",
    ] {
        if let Some(pos) = output.find(marker) {
            return (&output[..pos], &output[pos + marker.len()..]);
        }
    }
    if let Some(rest) = output.strip_prefix("Command output:") {
        return ("", rest.trim_start_matches(['\r', '\n']));
    }
    (output, "")
}

fn parse_signed_int_prefix(s: &str) -> Option<i32> {
    let trimmed = s.trim_start();
    let mut end = 0;
    for (idx, ch) in trimmed.char_indices() {
        if (idx == 0 && (ch == '-' || ch == '+')) || ch.is_ascii_digit() {
            end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    if end == 0 {
        return None;
    }
    trimmed[..end].parse::<i32>().ok()
}

fn parse_exit_code_from_header(header: &str) -> Option<i32> {
    let lower = header.to_ascii_lowercase();
    for needle in [
        "command exited with code ",
        "exited with code ",
        "exit code: ",
        "exit code ",
        "exit status: ",
        "exit status ",
    ] {
        if let Some(pos) = lower.find(needle) {
            let after = &header[pos + needle.len()..];
            if let Some(code) = parse_signed_int_prefix(after) {
                return Some(code);
            }
        }
    }
    None
}

fn parse_rust_test_results(body: &str) -> RustTestSummary {
    let mut summary = RustTestSummary::default();
    for line in body.lines() {
        let trimmed = line.trim();
        let Some(pos) = trimmed.find("test result:") else {
            continue;
        };
        let rest = trimmed[pos + "test result:".len()..].trim();
        summary.saw_summary = true;
        let is_ok = rest.starts_with("ok.") || rest.starts_with("ok ");
        if !is_ok {
            summary.any_failed = true;
        }
        let counts_part = rest.split_once('.').map_or(rest, |(_, after)| after);
        for clause in counts_part.split(';') {
            let mut parts = clause.split_whitespace();
            let (Some(num_str), Some(label)) = (parts.next(), parts.next()) else {
                continue;
            };
            let Ok(n) = num_str.parse::<u64>() else {
                continue;
            };
            if label == "passed" {
                summary.total_passed = summary.total_passed.saturating_add(n);
            } else if label == "failed" {
                summary.total_failed = summary.total_failed.saturating_add(n);
                if n > 0 {
                    summary.any_failed = true;
                }
            }
        }
    }
    summary
}

fn body_has_compile_error(body: &str) -> bool {
    body.lines().any(|line| {
        let lower = line.trim_start().to_ascii_lowercase();
        lower.starts_with("error: could not compile") || lower.starts_with("error: aborting due to")
    })
}

type CommandEvaluation = (
    OutcomeStatus,
    Option<i32>,
    Option<u64>,
    Option<u64>,
    bool,
    Option<&'static str>,
);

fn evaluate_command_output(
    kind: CommandKind,
    output: Option<&str>,
    structured_exit_code: Option<i32>,
    bypass_sandbox: bool,
) -> CommandEvaluation {
    let raw_output = output.unwrap_or("");
    if raw_output.trim().is_empty() && structured_exit_code.is_none() {
        return (
            OutcomeStatus::Inconclusive,
            None,
            None,
            None,
            false,
            Some("missing_command_output"),
        );
    }

    let (header, body) = split_command_output(raw_output);
    let header_lower = header.to_ascii_lowercase();

    if header_lower.contains("command failed to run") {
        let code = if header_lower.contains("powershell")
            || header_lower.contains("executable file not found")
            || header_lower.contains("not found in %path%")
            || header_lower.contains("not found in $path")
        {
            "shell_or_executable_not_found"
        } else {
            "command_failed_to_run"
        };
        return (OutcomeStatus::Blocked, None, None, None, false, Some(code));
    }

    if header_lower.contains("executable file not found")
        || header_lower.contains("not found in %path%")
        || header_lower.contains("not found in $path")
    {
        return (
            OutcomeStatus::Blocked,
            None,
            None,
            None,
            false,
            Some("shell_or_executable_not_found"),
        );
    }

    if [
        "denied by policy",
        "approval required",
        "requires approval",
        "rejected by user",
        "blocked by sandbox",
        "sandbox denied",
        "command was rejected",
        "command blocked",
    ]
    .iter()
    .any(|p| header_lower.contains(p))
    {
        return (
            OutcomeStatus::Blocked,
            None,
            None,
            None,
            false,
            Some("sandbox_or_policy_blocked"),
        );
    }

    let parsed_code = parse_exit_code_from_header(header);
    if let (Some(a), Some(b)) = (parsed_code, structured_exit_code)
        && a != b
    {
        return (
            OutcomeStatus::Inconclusive,
            None,
            None,
            None,
            false,
            Some("conflicting_exit_code"),
        );
    }
    let exit_code = parsed_code.or(structured_exit_code);

    let Some(code) = exit_code else {
        if [
            "status: running",
            "still running",
            "running in background",
            "command is still running",
        ]
        .iter()
        .any(|p| header_lower.contains(p))
        {
            return (
                OutcomeStatus::Running,
                None,
                None,
                None,
                false,
                Some("command_still_running"),
            );
        }
        return (
            OutcomeStatus::Inconclusive,
            None,
            None,
            None,
            false,
            Some("missing_exit_code"),
        );
    };

    let inspect_body = if body.is_empty() { raw_output } else { body };
    let test_summary = parse_rust_test_results(inspect_body);
    let tests_passed = test_summary
        .saw_summary
        .then_some(test_summary.total_passed);
    let tests_failed = test_summary
        .saw_summary
        .then_some(test_summary.total_failed);

    if code != 0 {
        let body_lower = inspect_body.to_ascii_lowercase();
        let blocked_in_body = [
            "executable file not found",
            "not found in %path%",
            "is not recognized as the name of a cmdlet",
            "is not recognized as an internal or external command",
            "failed to run: access is denied",
        ]
        .iter()
        .any(|p| body_lower.contains(p));
        if blocked_in_body {
            return (
                OutcomeStatus::Blocked,
                Some(code),
                tests_passed,
                tests_failed,
                false,
                Some("tool_not_found_or_denied"),
            );
        }
        return (
            OutcomeStatus::Failed,
            Some(code),
            tests_passed,
            tests_failed,
            false,
            Some("nonzero_exit_code"),
        );
    }

    let (status, detail_code) = match kind {
        CommandKind::Build => {
            if body_has_compile_error(inspect_body) {
                (OutcomeStatus::Failed, Some("compile_error_in_output"))
            } else {
                (OutcomeStatus::Succeeded, None)
            }
        }
        CommandKind::Test | CommandKind::BuildAndTest => {
            if body_has_compile_error(inspect_body) {
                (OutcomeStatus::Failed, Some("compile_error_in_output"))
            } else if test_summary.any_failed {
                (OutcomeStatus::Failed, Some("test_failure_in_output"))
            } else if !test_summary.saw_summary {
                (
                    OutcomeStatus::Inconclusive,
                    Some("no_test_results_observed"),
                )
            } else if test_summary.total_passed == 0 {
                (OutcomeStatus::Inconclusive, Some("zero_tests_passed"))
            } else {
                (OutcomeStatus::Succeeded, None)
            }
        }
        CommandKind::Ambiguous => (OutcomeStatus::Inconclusive, Some("ambiguous_command_form")),
        CommandKind::Other => (OutcomeStatus::Succeeded, None),
    };

    if bypass_sandbox {
        return (
            status,
            Some(code),
            tests_passed,
            tests_failed,
            false,
            detail_code.or(Some("sandbox_bypass_not_counted")),
        );
    }

    let counted = matches!(
        kind,
        CommandKind::Build | CommandKind::Test | CommandKind::BuildAndTest
    ) && status == OutcomeStatus::Succeeded;

    (
        status,
        Some(code),
        tests_passed,
        tests_failed,
        counted,
        detail_code,
    )
}

fn extract_str_field<'a>(
    obj: &'a serde_json::Map<String, serde_json::Value>,
    keys: &[&str],
) -> Option<&'a str> {
    for &key in keys {
        if let Some(s) = obj.get(key).and_then(serde_json::Value::as_str) {
            return Some(s);
        }
    }
    None
}

fn extract_bool_field(obj: &serde_json::Map<String, serde_json::Value>, keys: &[&str]) -> bool {
    for &key in keys {
        match obj.get(key) {
            Some(serde_json::Value::Bool(true)) => return true,
            Some(serde_json::Value::String(s)) if s.trim().eq_ignore_ascii_case("true") => {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn extract_i32_field(
    obj: &serde_json::Map<String, serde_json::Value>,
    keys: &[&str],
) -> Option<i32> {
    for &key in keys {
        if let Some(v) = obj.get(key).and_then(serde_json::Value::as_i64)
            && let Ok(code) = i32::try_from(v)
        {
            return Some(code);
        }
    }
    None
}

/// Extracts bounded, untrusted native engineering verification observations from an
/// already-validated AGY NDJSON stream without executing any commands.
pub fn extract_engineering_verification(ndjson: &str) -> EngineeringVerificationSummary {
    let mut step_cache: BTreeMap<u64, StepToolCache> = BTreeMap::new();
    let mut seq: u64 = 0;
    let mut last_file_edit_seq: Option<u64> = None;
    let mut cwd = PathBuf::new();
    let mut compiled_test_targets: BTreeSet<String> = BTreeSet::new();
    let mut observed: Vec<ObservedCommand> = Vec::new();
    let mut final_response: Option<String> = None;

    for line in ndjson.lines() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let Some(event) = value.get("event").and_then(serde_json::Value::as_str) else {
            continue;
        };

        if event == "init" {
            if let Some(dir) = value
                .pointer("/init/cwd")
                .and_then(serde_json::Value::as_str)
            {
                cwd = PathBuf::from(dir);
            }
            continue;
        }
        if event == "result" {
            if let Some(resp) = value
                .get("result")
                .and_then(|r| r.get("response"))
                .and_then(serde_json::Value::as_str)
            {
                final_response = Some(resp.to_string());
            }
            continue;
        }

        if event != "step_update" {
            continue;
        }
        let Some(update) = value
            .get("step_update")
            .and_then(serde_json::Value::as_object)
        else {
            continue;
        };
        let step_type = update
            .get("step_type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if step_type != "tool" {
            continue;
        }
        let Some(step_index) = update.get("step_index").and_then(serde_json::Value::as_u64) else {
            continue;
        };
        let state = update
            .get("state")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");

        let tool_info = update
            .get("tool_info")
            .and_then(serde_json::Value::as_object);
        let tool_name = update
            .get("tool_name")
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                tool_info
                    .and_then(|ti| ti.get("name"))
                    .and_then(serde_json::Value::as_str)
            })
            .unwrap_or("");
        let call_id = extract_str_field(update, &["call_id", "tool_call_id", "id"]).or_else(|| {
            tool_info.and_then(|ti| extract_str_field(ti, &["call_id", "tool_call_id", "id"]))
        });

        let params = tool_info
            .and_then(|ti| ti.get("parameters"))
            .and_then(serde_json::Value::as_object);

        let entry = step_cache.entry(step_index).or_default();
        if !tool_name.is_empty() {
            entry.tool_name = tool_name.to_string();
        }
        if entry.call_id.is_none()
            && let Some(cid) = call_id
        {
            entry.call_id = Some(cid.to_string());
        }
        if let Some(p) = params {
            if let Some(cmd) =
                extract_str_field(p, &["CommandLine", "command_line", "command", "cmd"])
            {
                entry.command_line = Some(cmd.to_string());
            }
            if let Some(cid) = extract_str_field(
                p,
                &["CommandId", "command_id", "TaskId", "task_id", "Id", "id"],
            ) {
                let trimmed = cid.trim();
                if !trimmed.is_empty() {
                    entry.command_id = Some(trimmed.to_string());
                }
            }
            if extract_bool_field(p, &["BypassSandbox", "bypass_sandbox"]) {
                entry.bypass_sandbox = true;
            }
        }
        if let Some(ti) = tool_info
            && extract_bool_field(ti, &["BypassSandbox", "bypass_sandbox"])
        {
            entry.bypass_sandbox = true;
        }

        if state != "DONE" {
            continue;
        }

        seq += 1;
        let cached = step_cache.remove(&step_index).unwrap_or_default();
        let resolved_tool = cached.tool_name.as_str();

        if is_file_mutating_tool(resolved_tool) {
            last_file_edit_seq = Some(seq);
            compiled_test_targets.clear();
            continue;
        }

        let output = tool_info.and_then(|ti| {
            extract_str_field(ti, &["output", "Output"]).or_else(|| {
                ti.get("result")
                    .and_then(serde_json::Value::as_object)
                    .and_then(|r| extract_str_field(r, &["output", "Output"]))
            })
        });
        let structured_exit = tool_info.and_then(|ti| {
            extract_i32_field(ti, &["exit_code", "ExitCode"]).or_else(|| {
                ti.get("result")
                    .and_then(serde_json::Value::as_object)
                    .and_then(|r| extract_i32_field(r, &["exit_code", "ExitCode"]))
            })
        });

        if resolved_tool == "run_command" {
            let cmd_line = cached.command_line.as_deref().unwrap_or("");
            let (kind, target) = classify_command_line(cmd_line, &compiled_test_targets, &cwd);
            let (status, exit_code, tests_passed, tests_failed, counted, detail_code) =
                evaluate_command_output(kind, output, structured_exit, cached.bypass_sandbox);

            if counted
                && !cached.bypass_sandbox
                && let Some(ref t) = target
            {
                compiled_test_targets.insert(t.clone());
            }

            let summary_text = if cmd_line.trim().is_empty() {
                "<missing_command_line>".to_string()
            } else {
                sanitize_command_summary(cmd_line)
            };

            observed.push(ObservedCommand {
                step_index,
                started_seq: seq,
                tool: "run_command",
                kind,
                command_summary: summary_text,
                status,
                exit_code,
                tests_passed,
                tests_failed,
                bypass_sandbox_requested: cached.bypass_sandbox,
                counted_as_verification: counted,
                detail_code,
                raw_output_for_id_match: (status == OutcomeStatus::Running)
                    .then(|| output.unwrap_or("").to_string()),
                call_id: cached.call_id,
                pending_rustc_test_target: (status == OutcomeStatus::Running)
                    .then_some(target)
                    .flatten(),
            });
        } else if resolved_tool == "command_status" {
            let target_id = cached.command_id.as_deref();
            let matched_idx = target_id.and_then(|id| {
                observed.iter().rposition(|obs| {
                    obs.tool == "run_command"
                        && obs.status == OutcomeStatus::Running
                        && (obs.call_id.as_deref() == Some(id)
                            || obs
                                .raw_output_for_id_match
                                .as_deref()
                                .is_some_and(|raw| raw.contains(id)))
                })
            });

            if let Some(idx) = matched_idx {
                let kind = observed[idx].kind;
                let bypass = observed[idx].bypass_sandbox_requested || cached.bypass_sandbox;
                let (status, exit_code, tests_passed, tests_failed, counted, detail_code) =
                    evaluate_command_output(kind, output, structured_exit, bypass);
                if status != OutcomeStatus::Running {
                    let obs = &mut observed[idx];
                    obs.status = status;
                    obs.exit_code = exit_code;
                    obs.tests_passed = tests_passed;
                    obs.tests_failed = tests_failed;
                    obs.bypass_sandbox_requested = bypass;
                    obs.counted_as_verification = counted;
                    obs.detail_code = detail_code;
                    obs.raw_output_for_id_match = None;
                    if counted
                        && !bypass
                        && obs.started_seq > last_file_edit_seq.unwrap_or(0)
                        && let Some(t) = obs.pending_rustc_test_target.take()
                    {
                        compiled_test_targets.insert(t);
                    }
                }
            } else {
                // Uncorrelated command_status: never count as verification, but preserve failures/blocks.
                let (status, exit_code, tests_passed, tests_failed, _, detail_code) =
                    evaluate_command_output(
                        CommandKind::Ambiguous,
                        output,
                        structured_exit,
                        cached.bypass_sandbox,
                    );
                let summary_text = match target_id {
                    Some(id) => sanitize_command_summary(&format!("command_status {id}")),
                    None => "command_status".to_string(),
                };
                observed.push(ObservedCommand {
                    step_index,
                    started_seq: seq,
                    tool: "command_status",
                    kind: CommandKind::Ambiguous,
                    command_summary: summary_text,
                    status,
                    exit_code,
                    tests_passed,
                    tests_failed,
                    bypass_sandbox_requested: cached.bypass_sandbox,
                    counted_as_verification: false,
                    detail_code: detail_code.or(Some("uncorrelated_command_status")),
                    raw_output_for_id_match: None,
                    call_id: cached.call_id,
                    pending_rustc_test_target: None,
                });
            }
        }
    }

    let mut counts = NativeCommandCounts {
        total: observed.len(),
        build: 0,
        test: 0,
        build_and_test: 0,
        other: 0,
        succeeded: 0,
        failed: 0,
        blocked: 0,
        inconclusive: 0,
        bypass_requested: 0,
        omitted: 0,
    };

    let edit_cutoff = last_file_edit_seq.unwrap_or(0);
    let mut post_edit_build_ok = false;
    let mut post_edit_test_ok = false;
    let mut post_edit_blocked_reason: Option<&'static str> = None;
    let mut post_edit_failed_reason: Option<&'static str> = None;
    let mut last_blocked_reason: Option<&'static str> = None;
    let mut saw_any_post_edit_cmd = false;
    let mut saw_any_verification_cmd_overall = false;
    let mut saw_any_verification_cmd_post_edit = false;

    for obs in &observed {
        match obs.kind {
            CommandKind::Build => {
                counts.build += 1;
                saw_any_verification_cmd_overall = true;
            }
            CommandKind::Test => {
                counts.test += 1;
                saw_any_verification_cmd_overall = true;
            }
            CommandKind::BuildAndTest => {
                counts.build_and_test += 1;
                saw_any_verification_cmd_overall = true;
            }
            CommandKind::Other => counts.other += 1,
            CommandKind::Ambiguous => {
                counts.other += 1;
                saw_any_verification_cmd_overall = true;
            }
        }
        match obs.status {
            OutcomeStatus::Succeeded => counts.succeeded += 1,
            OutcomeStatus::Failed => counts.failed += 1,
            OutcomeStatus::Blocked => {
                counts.blocked += 1;
                last_blocked_reason = obs.detail_code.or(Some("command_blocked"));
            }
            OutcomeStatus::Inconclusive | OutcomeStatus::Running => counts.inconclusive += 1,
        }
        if obs.bypass_sandbox_requested {
            counts.bypass_requested += 1;
        }

        if obs.started_seq <= edit_cutoff {
            continue;
        }
        saw_any_post_edit_cmd = true;
        if matches!(
            obs.kind,
            CommandKind::Build
                | CommandKind::Test
                | CommandKind::BuildAndTest
                | CommandKind::Ambiguous
        ) {
            saw_any_verification_cmd_post_edit = true;
        }

        match obs.status {
            OutcomeStatus::Blocked => {
                post_edit_blocked_reason = obs.detail_code.or(Some("command_blocked"));
                match obs.kind {
                    CommandKind::Build | CommandKind::BuildAndTest | CommandKind::Ambiguous => {
                        post_edit_build_ok = false;
                        post_edit_test_ok = false;
                    }
                    CommandKind::Test => {
                        post_edit_test_ok = false;
                    }
                    CommandKind::Other => {}
                }
            }
            OutcomeStatus::Failed | OutcomeStatus::Inconclusive | OutcomeStatus::Running => {
                post_edit_failed_reason = obs.detail_code.or(Some("verification_command_failed"));
                match obs.kind {
                    CommandKind::Build | CommandKind::BuildAndTest | CommandKind::Ambiguous => {
                        post_edit_build_ok = false;
                        post_edit_test_ok = false;
                    }
                    CommandKind::Test => {
                        post_edit_test_ok = false;
                    }
                    CommandKind::Other => {}
                }
            }
            OutcomeStatus::Succeeded => {
                if obs.counted_as_verification {
                    match obs.kind {
                        CommandKind::Build => {
                            post_edit_build_ok = true;
                            post_edit_blocked_reason = None;
                            post_edit_failed_reason = None;
                        }
                        CommandKind::Test => {
                            post_edit_test_ok = true;
                            post_edit_blocked_reason = None;
                            post_edit_failed_reason = None;
                        }
                        CommandKind::BuildAndTest => {
                            post_edit_build_ok = true;
                            post_edit_test_ok = true;
                            post_edit_blocked_reason = None;
                            post_edit_failed_reason = None;
                        }
                        CommandKind::Other | CommandKind::Ambiguous => {}
                    }
                }
            }
        }
    }

    let (state, reason) = if post_edit_build_ok
        && post_edit_test_ok
        && post_edit_blocked_reason.is_none()
        && post_edit_failed_reason.is_none()
    {
        (
            EngineeringVerificationState::NativeVerificationSucceeded,
            "native_build_and_tests_observed",
        )
    } else if let Some(blocked_reason) = post_edit_blocked_reason {
        (EngineeringVerificationState::Blocked, blocked_reason)
    } else if counts.blocked > 0 && !saw_any_post_edit_cmd {
        (
            EngineeringVerificationState::Blocked,
            last_blocked_reason.unwrap_or("command_blocked"),
        )
    } else if let Some(failed_reason) = post_edit_failed_reason {
        (
            EngineeringVerificationState::FailedOrInconclusive,
            failed_reason,
        )
    } else if post_edit_build_ok && !post_edit_test_ok {
        (
            EngineeringVerificationState::FailedOrInconclusive,
            "tests_not_observed",
        )
    } else if !post_edit_build_ok && post_edit_test_ok {
        (
            EngineeringVerificationState::FailedOrInconclusive,
            "build_not_observed",
        )
    } else if counts.bypass_requested > 0 {
        (
            EngineeringVerificationState::FailedOrInconclusive,
            "sandbox_bypass_not_counted",
        )
    } else if saw_any_verification_cmd_overall && !saw_any_verification_cmd_post_edit {
        (
            EngineeringVerificationState::FailedOrInconclusive,
            "verification_stale_after_edit",
        )
    } else if counts.failed > 0 || counts.inconclusive > 0 {
        (
            EngineeringVerificationState::FailedOrInconclusive,
            "verification_command_failed",
        )
    } else {
        (
            EngineeringVerificationState::FileDeliveryOnly,
            "no_verification_commands_observed",
        )
    };

    let command_outcomes_truncated = observed.len() > MAX_RECORDED_COMMANDS;
    let start_idx = observed.len().saturating_sub(MAX_RECORDED_COMMANDS);
    counts.omitted = start_idx;
    let command_outcomes: Vec<NativeCommandOutcome> = observed
        .into_iter()
        .skip(start_idx)
        .map(|obs| NativeCommandOutcome {
            step_index: obs.step_index,
            tool: obs.tool.to_string(),
            kind: obs.kind.as_str().to_string(),
            command_summary: obs.command_summary,
            status: obs.status.as_str().to_string(),
            exit_code: obs.exit_code,
            tests_passed: obs.tests_passed,
            tests_failed: obs.tests_failed,
            bypass_sandbox_requested: obs.bypass_sandbox_requested,
            counted_as_verification: obs.counted_as_verification,
            detail_code: obs.detail_code.map(str::to_string),
        })
        .collect();

    let final_response_excerpt = final_response.as_deref().map(build_response_excerpt);

    EngineeringVerificationSummary {
        untrusted_native_observation: true,
        independent_proof: false,
        state,
        reason: reason.to_string(),
        observed_build_succeeded: post_edit_build_ok,
        observed_tests_succeeded: post_edit_test_ok,
        sandbox_bypass_requested: counts.bypass_requested > 0,
        commands: counts,
        command_outcomes,
        command_outcomes_truncated,
        final_response_excerpt,
    }
}

fn map_execution_error(err: ExecutionError) -> &'static str {
    match err {
        ExecutionError::EmptyNdjson
        | ExecutionError::MalformedNdjsonLine { .. }
        | ExecutionError::UnknownEnvelope { .. }
        | ExecutionError::UnknownEnvelopeField { .. } => "stream_invalid",
        ExecutionError::StreamErrorEvent { .. } => "provider_error",
        ExecutionError::MissingInit
        | ExecutionError::DuplicateInit { .. }
        | ExecutionError::InvalidInitPayload { .. }
        | ExecutionError::InvalidSessionUuid(_)
        | ExecutionError::SessionMismatch { .. }
        | ExecutionError::ModelMismatch { .. }
        | ExecutionError::CwdMismatch { .. } => "provider_binding",
        ExecutionError::InvalidStepUpdate { .. }
        | ExecutionError::InvalidStepState { .. }
        | ExecutionError::InvalidStepType { .. }
        | ExecutionError::MissingToolIdentity { .. }
        | ExecutionError::InconsistentToolIdentity { .. }
        | ExecutionError::UnpairedToolDone { .. }
        | ExecutionError::DuplicateToolActive { .. }
        | ExecutionError::StepTypeMismatch { .. }
        | ExecutionError::ToolIdentityMismatch { .. }
        | ExecutionError::StepUpdateAfterDone { .. }
        | ExecutionError::StepError { .. }
        | ExecutionError::UnfinishedStep { .. } => "unexpected_step",
        ExecutionError::MissingResult
        | ExecutionError::DuplicateResult { .. }
        | ExecutionError::PostTerminalEvent { .. }
        | ExecutionError::InvalidResultPayload { .. }
        | ExecutionError::NonSuccessResultStatus { .. }
        | ExecutionError::InvalidFinishedReason { .. } => "result_invalid",
        ExecutionError::EmptyChangedPaths => "no_changes",
        ExecutionError::ChangedPathOutOfScope => "out_of_scope_change",
        ExecutionError::FailedCheck { .. } => "content_check_failed",
        _ => "assessment_failed",
    }
}

/// Runs the bound worktree handoff with injected capture and transport closures
/// (used by both production `run_worktree` and offline tests).
#[allow(clippy::too_many_arguments)]
pub fn execute_worktree_bound<C, S>(
    base: &Path,
    origin: &OriginBinding,
    run_id: RunId,
    verified: &VerifiedWorktree,
    req: &WorktreeRequest,
    canonical_task_prompt: &str,
    worker_prompt: &str,
    model: &str,
    capture: C,
    send: S,
) -> Result<HandoffStartReport, &'static str>
where
    C: FnOnce(&Path, &str, u64) -> Result<String, &'static str>,
    S: FnOnce(VerifiedQueueRequest) -> TransportObservation,
{
    let base_canon = canonicalize_local_dir(base)?;
    let origin_thread = origin.context().origin_thread_id().as_str().to_string();
    let allowed_set: BTreeSet<&str> = req.allowed.iter().map(String::as_str).collect();

    let job = Job::Live {
        prompt: canonical_task_prompt,
        worker: Box::new(move |_persisted_task| {
            // Confirm baseline did not drift before invoking the worker.
            let (pre_gitdir, pre_git_digest) =
                verify_worktree_git_file(&verified.canonical_cwd, &base_canon)
                    .map_err(|_| "worktree_git_changed")?;
            if pre_gitdir != verified.canonical_gitdir
                || pre_git_digest != verified.baseline.git_file_digest
            {
                return Err("worktree_git_changed");
            }
            let (pre_files, pre_digest) = collect_snapshot_files(&verified.canonical_cwd)?;
            if pre_files != verified.baseline.files || pre_digest != verified.baseline.digest {
                return Err("worktree_unstable");
            }

            // Execute exactly one bounded capture from the approved canonical worktree cwd.
            let captured_ndjson =
                capture(&verified.canonical_cwd, worker_prompt, req.timeout_secs)?;
            let turn = CapturedTurn::parse(model, &verified.canonical_cwd_str, &captured_ndjson)
                .map_err(map_execution_error)?;

            // Verify linked .git pointer was not modified during execution.
            let (post_gitdir, post_git_digest) =
                verify_worktree_git_file(&verified.canonical_cwd, &base_canon)
                    .map_err(|_| "worktree_git_changed")?;
            if post_gitdir != verified.canonical_gitdir
                || post_git_digest != verified.baseline.git_file_digest
            {
                return Err("worktree_git_changed");
            }

            // Collect independent after snapshot and detect additions, edits, and deletes.
            let (after_files, after_digest) = collect_snapshot_files(&verified.canonical_cwd)?;
            let mut added: Vec<(String, String)> = Vec::new();
            let mut modified: Vec<(String, String, String)> = Vec::new();
            let mut deleted: Vec<(String, String)> = Vec::new();

            for (path, before_hash) in &verified.baseline.files {
                match after_files.get(path) {
                    None => deleted.push((path.clone(), before_hash.clone())),
                    Some(after_hash) if after_hash != before_hash => {
                        modified.push((path.clone(), before_hash.clone(), after_hash.clone()));
                    }
                    Some(_) => {}
                }
            }
            for (path, after_hash) in &after_files {
                if !verified.baseline.files.contains_key(path) {
                    added.push((path.clone(), after_hash.clone()));
                }
            }

            if added.is_empty() && modified.is_empty() && deleted.is_empty() {
                return Err("no_changes");
            }

            for (path, _) in &added {
                if !allowed_set.contains(path.as_str()) {
                    return Err("out_of_scope_change");
                }
            }
            for (path, _, _) in &modified {
                if !allowed_set.contains(path.as_str()) {
                    return Err("out_of_scope_change");
                }
            }
            for (path, _) in &deleted {
                if !allowed_set.contains(path.as_str()) {
                    return Err("out_of_scope_change");
                }
            }
            if !deleted.is_empty() {
                return Err("deletions_not_allowed");
            }

            // Build sorted list of changed files and run independent content checks.
            let mut changes: Vec<ChangedFileSummary> =
                Vec::with_capacity(added.len() + modified.len());
            for (path, after_sha256) in added {
                changes.push(ChangedFileSummary {
                    path,
                    kind: "added".to_string(),
                    before_sha256: None,
                    after_sha256,
                });
            }
            for (path, before_sha256, after_sha256) in modified {
                changes.push(ChangedFileSummary {
                    path,
                    kind: "modified".to_string(),
                    before_sha256: Some(before_sha256),
                    after_sha256,
                });
            }
            changes.sort_by(|a, b| a.path.cmp(&b.path));

            for change in &changes {
                verify_changed_file_content(
                    &verified.canonical_cwd,
                    &change.path,
                    &change.after_sha256,
                )?;
            }

            // Recheck worktree snapshot stability after independent content checks.
            let (recheck_gitdir, recheck_git_digest) =
                verify_worktree_git_file(&verified.canonical_cwd, &base_canon)
                    .map_err(|_| "worktree_git_changed")?;
            if recheck_gitdir != verified.canonical_gitdir
                || recheck_git_digest != verified.baseline.git_file_digest
            {
                return Err("worktree_git_changed");
            }
            let (recheck_files, recheck_digest) = collect_snapshot_files(&verified.canonical_cwd)?;
            if recheck_files != after_files || recheck_digest != after_digest {
                return Err("worktree_unstable");
            }

            let allowed_refs: Vec<&str> = req.allowed.iter().map(String::as_str).collect();
            let changed_refs: Vec<&str> = changes.iter().map(|c| c.path.as_str()).collect();
            let required_checks = [CHECK_UTF8_NONEMPTY_NO_NUL, CHECK_WORKTREE_STABLE];
            let observed_checks = [(CHECK_UTF8_NONEMPTY_NO_NUL, 0), (CHECK_WORKTREE_STABLE, 0)];

            turn.assess(
                development::TASK,
                &origin_thread,
                &allowed_refs,
                &changed_refs,
                &required_checks,
                &observed_checks,
            )
            .map_err(map_execution_error)?;

            let engineering_verification = extract_engineering_verification(&captured_ndjson);

            let summary = WorktreeDeliverySummary {
                schema: WORKTREE_SUMMARY_SCHEMA.to_string(),
                worktree: verified.canonical_cwd_str.clone(),
                session: turn.session().as_str().to_string(),
                model: model.to_string(),
                baseline_digest: verified.baseline.digest.as_str().to_string(),
                after_digest: after_digest.as_str().to_string(),
                allowed: req.allowed.clone(),
                changes,
                checks: vec![
                    CheckSummary {
                        name: CHECK_UTF8_NONEMPTY_NO_NUL.to_string(),
                        exit_code: 0,
                        passed: true,
                    },
                    CheckSummary {
                        name: CHECK_WORKTREE_STABLE.to_string(),
                        exit_code: 0,
                        passed: true,
                    },
                ],
                note: "Host-generated untrusted worktree summary; built-in checks verify file integrity only, and engineering_verification records untrusted native stream observations (not independent proof). Review worktree changes and run independent verification before accepting.".to_string(),
                engineering_verification: Some(engineering_verification),
            };
            let summary_json = serde_json::to_string(&summary).map_err(|_| "summary_too_large")?;
            if summary_json.len() > MAX_ANSWER {
                return Err("summary_too_large");
            }

            Ok(Proposal {
                text: summary_json,
                model: model.to_string(),
                total_tokens: extract_total_tokens(&captured_ndjson),
            })
        }),
    };

    development::start_bound(base, origin, run_id, job, send)
        .map_err(|_| "handoff_interrupted_check_pending")
}

/// Offline helper that validates the linked worktree, binds the canonical task prompt,
/// and executes one bounded worktree handoff using injected capture and transport closures.
pub fn execute_worktree_with_deps<C, S>(
    base: &Path,
    origin: &OriginBinding,
    run_id: RunId,
    req: &WorktreeRequest,
    model: &str,
    capture: C,
    send: S,
) -> Result<HandoffStartReport, &'static str>
where
    C: FnOnce(&Path, &str, u64) -> Result<String, &'static str>,
    S: FnOnce(VerifiedQueueRequest) -> TransportObservation,
{
    let verified = verify_linked_worktree(base, Path::new(&req.worktree))?;
    verify_allowed_paths_in_worktree(&verified.canonical_cwd, &req.allowed)?;
    let canonical_task_prompt = build_canonical_task_prompt(&verified, req)?;
    let worker_prompt = build_worker_prompt(&verified.canonical_cwd_str, req)?;
    execute_worktree_bound(
        base,
        origin,
        run_id,
        &verified,
        req,
        &canonical_task_prompt,
        &worker_prompt,
        model,
        capture,
        send,
    )
}

/// Production Windows entrypoint for `pairtern handoff worktree`.
///
/// Resolves `CODEX_THREAD_ID` from host environment only, verifies the disjoint linked
/// Git worktree and baseline, verifies live profile pins/context/account/quota, reserves
/// the run exclusively, runs `capture_agy` once, verifies changes and content checks, and
/// delivers the host-generated JSON summary via existing `NativeTransport`.
pub fn run_worktree(
    base: &Path,
    req: &WorktreeRequest,
) -> Result<HandoffStartReport, &'static str> {
    let raw = match env::var_os("CODEX_THREAD_ID") {
        None => return Err("origin_missing"),
        Some(v) => v.into_string().map_err(|_| "origin_invalid")?,
    };
    let origin = OriginBinding::resolve(Some(raw.as_str())).map_err(|err| match err {
        HostError::MissingSessionUuid => "origin_missing",
        _ => "origin_invalid",
    })?;

    let verified = verify_linked_worktree(base, Path::new(&req.worktree))?;
    verify_allowed_paths_in_worktree(&verified.canonical_cwd, &req.allowed)?;
    let canonical_task_prompt = build_canonical_task_prompt(&verified, req)?;
    let worker_prompt = build_worker_prompt(&verified.canonical_cwd_str, req)?;
    let run_id = crate::workflow::generate_run_id("dev").map_err(|_| "run_id")?;

    live::run_with_live_profile(
        Some(&verified.canonical_cwd),
        &run_id,
        |exe, agy_sha512, send| {
            execute_worktree_bound(
                base,
                &origin,
                run_id.clone(),
                &verified,
                req,
                &canonical_task_prompt,
                &worker_prompt,
                live::MODEL,
                |cwd, prompt, timeout| live::capture_agy(exe, agy_sha512, cwd, prompt, timeout),
                send,
            )
        },
    )
}

#[cfg(test)]
mod m37c_tests {
    use super::*;
    use crate::{
        DeliveryOutcome, RunState, UntrustedDeliveryEvidence, claim_handoff,
        generate_unique_run_id, inspect_handoff_notification, load_review_evidence,
    };
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    const ORIGIN_UUID: &str = "11111111-2222-4333-8444-555555555555";
    const AGY_SESSION_UUID: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    const TEST_MODEL: &str = "gemini-4-neon-high";

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

    struct LocalWorktreeFixture {
        root: PathBuf,
        store_base: PathBuf,
        worktree: PathBuf,
    }

    impl LocalWorktreeFixture {
        fn new(label: &str) -> Self {
            let pid = std::process::id();
            let base = env::temp_dir();
            let mut root = None;
            for _ in 0..256 {
                let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
                let candidate = base.join(format!("pairtern-m37c-{label}-{pid}-{seq}"));
                if fs::create_dir(&candidate).is_ok() {
                    root = Some(candidate);
                    break;
                }
            }
            let root = root.expect("unique temp root");
            let store_base = root.join("store-base");
            let gitdir = root.join("main-git").join("worktrees").join("wt1");
            let worktree = root.join("linked-wt");
            fs::create_dir_all(&store_base).unwrap();
            fs::create_dir_all(&gitdir).unwrap();
            fs::create_dir_all(worktree.join("src")).unwrap();
            let gitdir_str = gitdir.to_str().unwrap().replace('\\', "/");
            fs::write(worktree.join(".git"), format!("gitdir: {gitdir_str}\n")).unwrap();
            let back_ptr = worktree.join(".git");
            fs::write(
                gitdir.join("gitdir"),
                format!("{}\n", back_ptr.to_str().unwrap().replace('\\', "/")),
            )
            .unwrap();
            fs::write(
                worktree.join("src").join("lib.rs"),
                "pub fn v() -> u32 { 1 }\n",
            )
            .unwrap();
            Self {
                root,
                store_base,
                worktree,
            }
        }
    }

    impl Drop for LocalWorktreeFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn init_event(cwd: &str, permission_mode: &str) -> String {
        json!({
            "event": "init",
            "conversation_id": AGY_SESSION_UUID,
            "init": {
                "model": TEST_MODEL,
                "permission_mode": permission_mode,
                "cwd": cwd
            }
        })
        .to_string()
    }

    fn write_file_steps(step_index: u64) -> [String; 2] {
        let active = json!({
            "event": "step_update",
            "conversation_id": AGY_SESSION_UUID,
            "step_update": {
                "conversation_id": AGY_SESSION_UUID,
                "step_index": step_index,
                "step_type": "tool",
                "state": "ACTIVE",
                "tool_name": "write_file",
                "call_id": format!("call-{step_index}")
            }
        })
        .to_string();
        let done = json!({
            "event": "step_update",
            "conversation_id": AGY_SESSION_UUID,
            "step_update": {
                "conversation_id": AGY_SESSION_UUID,
                "step_index": step_index,
                "step_type": "tool",
                "state": "DONE",
                "tool_name": "write_file",
                "call_id": format!("call-{step_index}")
            }
        })
        .to_string();
        [active, done]
    }

    fn run_command_steps(
        step_index: u64,
        command_line: &str,
        bypass_sandbox: Option<bool>,
        output: Option<&str>,
    ) -> [String; 2] {
        let mut params = serde_json::Map::new();
        params.insert("CommandLine".to_string(), json!(command_line));
        if let Some(bypass) = bypass_sandbox {
            params.insert("BypassSandbox".to_string(), json!(bypass));
        }
        let active = json!({
            "event": "step_update",
            "conversation_id": AGY_SESSION_UUID,
            "step_update": {
                "conversation_id": AGY_SESSION_UUID,
                "step_index": step_index,
                "step_type": "tool",
                "state": "ACTIVE",
                "tool_name": "run_command",
                "call_id": format!("call-{step_index}"),
                "tool_info": {
                    "name": "run_command",
                    "parameters": params
                }
            }
        })
        .to_string();
        let mut done_info = serde_json::Map::new();
        done_info.insert("name".to_string(), json!("run_command"));
        done_info.insert("parameters".to_string(), serde_json::Value::Object(params));
        if let Some(out) = output {
            done_info.insert("output".to_string(), json!(out));
        }
        let done = json!({
            "event": "step_update",
            "conversation_id": AGY_SESSION_UUID,
            "step_update": {
                "conversation_id": AGY_SESSION_UUID,
                "step_index": step_index,
                "step_type": "tool",
                "state": "DONE",
                "tool_name": "run_command",
                "call_id": format!("call-{step_index}"),
                "tool_info": done_info
            }
        })
        .to_string();
        [active, done]
    }

    fn command_status_steps(step_index: u64, command_id: &str, output: &str) -> [String; 2] {
        let params = json!({ "CommandId": command_id });
        let active = json!({
            "event": "step_update",
            "conversation_id": AGY_SESSION_UUID,
            "step_update": {
                "conversation_id": AGY_SESSION_UUID,
                "step_index": step_index,
                "step_type": "tool",
                "state": "ACTIVE",
                "tool_name": "command_status",
                "call_id": format!("call-{step_index}"),
                "tool_info": {
                    "name": "command_status",
                    "parameters": params
                }
            }
        })
        .to_string();
        let done = json!({
            "event": "step_update",
            "conversation_id": AGY_SESSION_UUID,
            "step_update": {
                "conversation_id": AGY_SESSION_UUID,
                "step_index": step_index,
                "step_type": "tool",
                "state": "DONE",
                "tool_name": "command_status",
                "call_id": format!("call-{step_index}"),
                "tool_info": {
                    "name": "command_status",
                    "parameters": params,
                    "output": output
                }
            }
        })
        .to_string();
        [active, done]
    }

    fn result_event(response: &str) -> String {
        json!({
            "event": "result",
            "conversation_id": AGY_SESSION_UUID,
            "result": {
                "conversation_id": AGY_SESSION_UUID,
                "status": "SUCCESS",
                "response": response,
                "finished_reason": "stop",
                "usage": { "total_tokens": 99 }
            }
        })
        .to_string()
    }

    fn run_end_to_end(
        label: &str,
        build_stream: impl FnOnce(&str) -> String,
    ) -> (HandoffStartReport, WorktreeDeliverySummary, String) {
        let fx = LocalWorktreeFixture::new(label);
        let req_json = json!({
            "worktree": fx.worktree.to_str().unwrap(),
            "prompt": "Update src/lib.rs and verify",
            "allowed": ["src/lib.rs"],
            "timeout_secs": 120
        })
        .to_string();
        let req = parse_worktree_request(req_json.as_bytes()).unwrap();
        let origin = OriginBinding::resolve(Some(ORIGIN_UUID)).unwrap();
        let run_id = generate_unique_run_id().unwrap();
        let mut notified_msg = String::new();

        let report = execute_worktree_with_deps(
            &fx.store_base,
            &origin,
            run_id.clone(),
            &req,
            TEST_MODEL,
            |cwd, _, _| {
                fs::write(cwd.join("src").join("lib.rs"), "pub fn v() -> u32 { 42 }\n").unwrap();
                Ok(build_stream(cwd.to_str().unwrap()))
            },
            |qreq| {
                let args = qreq.arguments();
                notified_msg = args[4].clone();
                TransportObservation::CleanExit
            },
        )
        .unwrap_or_else(|e| {
            let st = crate::query_status(&fx.store_base, &run_id);
            let sim = crate::trusted::start_with_transport(
                &fx.store_base,
                &origin,
                crate::HandoffStartOptions::new(crate::SimulationScenario::Correct),
                |_| TransportObservation::CleanExit,
            );
            panic!("execute_worktree_with_deps failed: {e}; status={st:?}; sim={sim:?}");
        });

        assert_eq!(report.delivery_outcome, DeliveryOutcome::Success);
        assert_eq!(report.status.state, RunState::AwaitingReview);
        let inspection =
            inspect_handoff_notification(&fx.store_base, origin.context(), &run_id).unwrap();
        assert_eq!(inspection.status.state, RunState::AwaitingReview);
        let grant = claim_handoff(&fx.store_base, origin.context(), &run_id).unwrap();
        let ev =
            load_review_evidence(&fx.store_base, origin.context(), &grant.claim_receipt).unwrap();
        let UntrustedDeliveryEvidence::Development(dev) = ev.untrusted_evidence else {
            panic!("expected development delivery");
        };
        let proposal = dev.proposal.expect("proposal summary");
        let summary: WorktreeDeliverySummary = serde_json::from_str(&proposal.text).unwrap();
        (report, summary, notified_msg)
    }

    #[test]
    fn m37c_missing_shell_blocked_regression_task033() {
        let missing_ps = "Command failed to run: exec: \"powershell\": executable file not found in %PATH%.\n\nNo output from the command.";
        let (_, summary, notified_msg) = run_end_to_end("task033", |cwd| {
            let mut lines = vec![init_event(cwd, "request-review")];
            lines.extend(write_file_steps(1));
            lines.extend(run_command_steps(
                2,
                r#"& "C:\Users\Dev\.rustup\toolchains\1.101\bin\rustc.exe" --test src\lib.rs -o target\t.exe"#,
                Some(false),
                Some(missing_ps),
            ));
            lines.extend(run_command_steps(
                3,
                r#"& "C:\Users\Dev\.rustup\toolchains\1.101\bin\rustc.exe" --test src\lib.rs -o target\t.exe"#,
                Some(true),
                Some(missing_ps),
            ));
            lines.push(result_event(
                "Wrote src/lib.rs. 0/5 tests ran because powershell was not found in PATH.",
            ));
            lines.join("\n")
        });

        // File evidence stays available for independent review.
        assert_eq!(summary.changes.len(), 1);
        assert_eq!(summary.changes[0].path, "src/lib.rs");
        assert_eq!(summary.checks.len(), 2);

        // Notification must never include excerpt or command output.
        assert!(!notified_msg.contains("powershell"));
        assert!(!notified_msg.contains("0/5 tests"));

        let ev = summary
            .engineering_verification
            .expect("engineering verification summary");
        assert!(ev.untrusted_native_observation);
        assert!(!ev.independent_proof);
        assert_eq!(ev.state, EngineeringVerificationState::Blocked);
        assert_eq!(ev.reason, "shell_or_executable_not_found");
        assert!(!ev.observed_build_succeeded);
        assert!(!ev.observed_tests_succeeded);
        assert!(ev.sandbox_bypass_requested);
        assert_eq!(ev.commands.total, 2);
        assert_eq!(ev.commands.blocked, 2);
        assert_eq!(ev.commands.bypass_requested, 1);
        assert!(!ev.command_outcomes[0].bypass_sandbox_requested);
        assert!(ev.command_outcomes[1].bypass_sandbox_requested);
        assert!(!ev.command_outcomes[1].counted_as_verification);
        let excerpt = ev.final_response_excerpt.expect("response excerpt");
        assert!(excerpt.untrusted);
        assert!(excerpt.text.contains("0/5 tests ran"));
    }

    #[test]
    fn m37c_contradictory_success_response_still_blocked() {
        let missing_ps = "Command failed to run: exec: \"powershell\": executable file not found in %PATH%.\n\nNo output from the command.";
        let (_, summary, _) = run_end_to_end("contradictory", |cwd| {
            let mut lines = vec![init_event(cwd, "request-review")];
            lines.extend(write_file_steps(1));
            lines.extend(run_command_steps(
                2,
                "cargo test --frozen",
                Some(false),
                Some(missing_ps),
            ));
            lines.push(result_event(
                "Everything compiled cleanly and all 5/5 tests passed with zero errors!",
            ));
            lines.join("\n")
        });

        let ev = summary.engineering_verification.unwrap();
        assert_eq!(ev.state, EngineeringVerificationState::Blocked);
        assert!(!ev.observed_build_succeeded);
        assert!(!ev.observed_tests_succeeded);
    }

    #[test]
    fn m37c_bypass_sandbox_flagged_and_never_counted_as_verification() {
        let passing_output = "Duration: 4s\nCommand exited with code 0.\n\nCommand output:\nrunning 5 tests\ntest a ... ok\ntest result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n";
        let (_, summary, _) = run_end_to_end("bypass", |cwd| {
            let mut lines = vec![init_event(cwd, "request-review")];
            lines.extend(write_file_steps(1));
            lines.extend(run_command_steps(
                2,
                "cargo test --frozen",
                Some(true),
                Some(passing_output),
            ));
            lines.push(result_event("Ran cargo test with bypass; 5 passed."));
            lines.join("\n")
        });

        let ev = summary.engineering_verification.unwrap();
        assert!(ev.sandbox_bypass_requested);
        assert_eq!(ev.commands.bypass_requested, 1);
        assert!(!ev.observed_build_succeeded);
        assert!(!ev.observed_tests_succeeded);
        assert_eq!(ev.state, EngineeringVerificationState::FailedOrInconclusive);
        assert_eq!(ev.reason, "sandbox_bypass_not_counted");
        assert!(ev.command_outcomes[0].bypass_sandbox_requested);
        assert!(!ev.command_outcomes[0].counted_as_verification);
    }

    #[test]
    fn m37c_no_verification_commands_is_file_delivery_only() {
        // Case A: write_file only, even if AI text claims tests passed.
        let (_, summary_a, _) = run_end_to_end("no-verif-a", |cwd| {
            let mut lines = vec![init_event(cwd, "request-review")];
            lines.extend(write_file_steps(1));
            lines.push(result_event("Updated file and all unit tests passed."));
            lines.join("\n")
        });
        let ev_a = summary_a.engineering_verification.unwrap();
        assert_eq!(ev_a.state, EngineeringVerificationState::FileDeliveryOnly);
        assert!(!ev_a.observed_build_succeeded);
        assert!(!ev_a.observed_tests_succeeded);
        assert_eq!(ev_a.commands.total, 0);

        // Case B: arbitrary exit-0 command (not build/test) does not count as verification.
        let (_, summary_b, _) = run_end_to_end("no-verif-b", |cwd| {
            let mut lines = vec![init_event(cwd, "request-review")];
            lines.extend(write_file_steps(1));
            lines.extend(run_command_steps(
                2,
                "echo all tests passed",
                Some(false),
                Some("Duration: 0s\nCommand exited with code 0.\n\nCommand output:\nall tests passed\n"),
            ));
            lines.push(result_event("Done, command exited 0."));
            lines.join("\n")
        });
        let ev_b = summary_b.engineering_verification.unwrap();
        assert_eq!(ev_b.state, EngineeringVerificationState::FileDeliveryOnly);
        assert_eq!(ev_b.commands.total, 1);
        assert_eq!(ev_b.commands.other, 1);
        assert!(!ev_b.command_outcomes[0].counted_as_verification);
    }

    #[test]
    fn m37c_nonzero_exit_classified_failed_or_inconclusive() {
        let build_ok =
            "Duration: 2s\nCommand exited with code 0.\n\nCommand output:\nFinished dev profile\n";
        let test_fail = "Duration: 3s\nCommand exited with code 101.\n\nCommand output:\nrunning 5 tests\ntest result: FAILED. 3 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out\n";
        let (_, summary, _) = run_end_to_end("nonzero", |cwd| {
            let mut lines = vec![init_event(cwd, "request-review")];
            lines.extend(write_file_steps(1));
            lines.extend(run_command_steps(
                2,
                "cargo build --frozen",
                Some(false),
                Some(build_ok),
            ));
            lines.extend(run_command_steps(
                3,
                "cargo test --frozen",
                Some(false),
                Some(test_fail),
            ));
            lines.push(result_event("Build passed, 2 tests failed."));
            lines.join("\n")
        });

        let ev = summary.engineering_verification.unwrap();
        assert_eq!(ev.state, EngineeringVerificationState::FailedOrInconclusive);
        assert_eq!(ev.reason, "nonzero_exit_code");
        assert!(!ev.observed_tests_succeeded);
        assert_eq!(ev.commands.succeeded, 1);
        assert_eq!(ev.commands.failed, 1);
        assert_eq!(ev.command_outcomes[1].exit_code, Some(101));
        assert_eq!(ev.command_outcomes[1].tests_passed, Some(3));
        assert_eq!(ev.command_outcomes[1].tests_failed, Some(2));
    }

    #[test]
    fn m37c_bind_test_binary_to_output_directory() {
        let cwd = Path::new(r"D:\Lab Project");
        let (_, target) = classify_command_line(
            "rustc --test src/lib.rs -o target/pages.exe",
            &BTreeSet::new(),
            cwd,
        );
        let targets = BTreeSet::from([target.unwrap()]);
        for (cmd, expected) in [
            (r".\target\pages.exe", true),
            (r#"& "d:\Lab Project\TARGET\pages.exe""#, true),
            (r".\stale\pages.exe", false),
            (r#"& "D:\Other\Target\pages.exe""#, false),
            (r".\target\..\stale\pages.exe", false),
            ("pages.exe", false),
        ] {
            let (kind, _) = classify_command_line(cmd, &targets, cwd);
            assert_eq!(matches!(kind, CommandKind::Test), expected, "{cmd}");
        }
    }

    #[test]
    fn m37c_successful_build_and_tests_quoted_rustc_cargo_fix_retest_and_command_status() {
        let rustc_ok = "Duration: 2s\nCommand exited with code 0.\n\nNo output from the command.";
        let exe_ok = "Duration: 1s\nCommand exited with code 0.\n\nCommand output:\nrunning 5 tests\ntest t1 ... ok\n\ntest result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n";

        // Subcase A: absolute quoted rustc --test and resulting exe.
        let (_, summary_a, _) = run_end_to_end("rustc-quoted", |cwd| {
            let mut lines = vec![init_event(cwd, "request-review")];
            lines.extend(write_file_steps(1));
            lines.extend(run_command_steps(
                2,
                r#"& "C:\Users\Dev User\.rustup\toolchains\1.101\bin\rustc.exe" --edition 2024 --test src\lib.rs -o target\unit_tests.exe"#,
                Some(false),
                Some(rustc_ok),
            ));
            lines.extend(run_command_steps(
                3,
                r#"& ".\target\unit_tests.exe""#,
                Some(false),
                Some(exe_ok),
            ));
            lines.push(result_event(
                "Compiled with rustc --test and 5/5 tests passed.",
            ));
            lines.join("\n")
        });
        let ev_a = summary_a.engineering_verification.unwrap();
        assert_eq!(
            ev_a.state,
            EngineeringVerificationState::NativeVerificationSucceeded
        );
        assert!(ev_a.untrusted_native_observation);
        assert!(!ev_a.independent_proof);
        assert!(ev_a.observed_build_succeeded);
        assert!(ev_a.observed_tests_succeeded);
        assert!(!ev_a.sandbox_bypass_requested);
        assert_eq!(ev_a.commands.build, 1);
        assert_eq!(ev_a.commands.test, 1);
        assert_eq!(ev_a.command_outcomes[1].tests_passed, Some(5));

        // Subcase B: normal fix/retest cycle with cargo test.
        let fail_out = "Duration: 1s\nCommand exited with code 101.\n\nCommand output:\ntest result: FAILED. 4 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n";
        let pass_out = "Duration: 2s\nCommand exited with code 0.\n\nCommand output:\ntest result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n";
        let (_, summary_b, _) = run_end_to_end("fix-retest", |cwd| {
            let mut lines = vec![init_event(cwd, "request-review")];
            lines.extend(write_file_steps(1));
            lines.extend(run_command_steps(
                2,
                "cargo test --frozen",
                Some(false),
                Some(fail_out),
            ));
            lines.extend(write_file_steps(3));
            lines.extend(run_command_steps(
                4,
                "cargo build --frozen",
                Some(false),
                Some("Duration: 1s\nCommand exited with code 0.\n\nCommand output:\nFinished\n"),
            ));
            lines.extend(run_command_steps(
                5,
                "cargo test --frozen",
                Some(false),
                Some(pass_out),
            ));
            lines.push(result_event(
                "Fixed failing test and re-ran cargo build + cargo test.",
            ));
            lines.join("\n")
        });
        let ev_b = summary_b.engineering_verification.unwrap();
        assert_eq!(
            ev_b.state,
            EngineeringVerificationState::NativeVerificationSucceeded
        );
        assert_eq!(ev_b.commands.failed, 1);
        assert_eq!(ev_b.commands.succeeded, 2);

        // Subcase C: backgrounded run_command completed by command_status.
        let (_, summary_c, _) = run_end_to_end("cmd-status", |cwd| {
            let mut lines = vec![init_event(cwd, "request-review")];
            lines.extend(write_file_steps(1));
            lines.extend(run_command_steps(
                2,
                "cargo test --frozen",
                Some(false),
                Some("Command running in background.\nCommand ID: bg-cmd-42\n"),
            ));
            lines.extend(command_status_steps(
                3,
                "bg-cmd-42",
                "Status: DONE\nCommand exited with code 0.\n\nCommand output:\ntest result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n",
            ));
            lines.push(result_event(
                "Background cargo test finished with 3 passed.",
            ));
            lines.join("\n")
        });
        let ev_c = summary_c.engineering_verification.unwrap();
        assert_eq!(
            ev_c.state,
            EngineeringVerificationState::NativeVerificationSucceeded
        );
        assert_eq!(ev_c.commands.total, 1);
        assert_eq!(ev_c.command_outcomes[0].tests_passed, Some(3));
    }

    #[test]
    fn m37c_truncation_redaction_and_max_answer_bounds() {
        let mut lines = vec![init_event(r"D:\wt", "request-review")];
        lines.extend(write_file_steps(1));
        for i in 0..20u64 {
            let cmd = format!(
                "cargo build --frozen # OPENAI_API_KEY=sk-1234567890abcdef {}",
                "x".repeat(220)
            );
            lines.extend(run_command_steps(
                i + 2,
                &cmd,
                Some(false),
                Some("Duration: 1s\nCommand exited with code 0.\n\nCommand output:\nRAW_STDOUT_SECRET_LINE\nFinished\n"),
            ));
        }
        let long_resp = format!(
            "Summary with SECRET_MARKER and Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig and API_KEY=sk-999999999\n```rust\npub fn leaked_source_code() {{}}\n```\n{}",
            "detailed note ".repeat(80)
        );
        lines.push(result_event(&long_resp));
        let stream = lines.join("\n");

        let ev = extract_engineering_verification(&stream);
        assert_eq!(ev.commands.total, 20);
        assert_eq!(ev.commands.omitted, 4);
        assert!(ev.command_outcomes_truncated);
        assert_eq!(ev.command_outcomes.len(), MAX_RECORDED_COMMANDS);
        for outcome in &ev.command_outcomes {
            assert!(outcome.command_summary.len() <= MAX_COMMAND_SUMMARY_BYTES);
            assert!(outcome.command_summary.contains("[REDACTED]"));
            assert!(!outcome.command_summary.contains("sk-1234567890abcdef"));
        }

        // Old v1 summary JSON without engineering_verification remains schema-compatible.
        let legacy_json = json!({
            "schema": WORKTREE_SUMMARY_SCHEMA,
            "worktree": r"D:\wt",
            "session": AGY_SESSION_UUID,
            "model": TEST_MODEL,
            "baseline_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
            "after_digest": "sha256:1111111111111111111111111111111111111111111111111111111111111111",
            "allowed": ["src/lib.rs"],
            "changes": [],
            "checks": [],
            "note": "legacy"
        })
        .to_string();
        let legacy: WorktreeDeliverySummary = serde_json::from_str(&legacy_json).unwrap();
        assert!(legacy.engineering_verification.is_none());

        let excerpt = ev.final_response_excerpt.as_ref().unwrap();
        assert!(excerpt.untrusted);
        assert!(excerpt.truncated);
        assert!(excerpt.text.len() <= MAX_RESPONSE_EXCERPT_BYTES);
        assert!(excerpt.original_bytes > MAX_RESPONSE_EXCERPT_BYTES);

        let serialized = serde_json::to_string(&ev).unwrap();
        assert!(serialized.len() < MAX_ANSWER);
        for forbidden in [
            "SECRET_MARKER",
            "sk-1234567890abcdef",
            "sk-999999999",
            "eyJhbGciOiJIUzI1NiJ9",
            "leaked_source_code",
            "RAW_STDOUT_SECRET_LINE",
        ] {
            assert!(
                !serialized.contains(forbidden),
                "summary must not leak '{forbidden}'"
            );
        }
    }

    #[test]
    fn m37c_build_only_stale_edit_zero_tests_and_missing_output_are_inconclusive() {
        let build_ok = "Duration: 1s\nCommand exited with code 0.\n\nCommand output:\nFinished\n";
        let test_ok = "Duration: 1s\nCommand exited with code 0.\n\nCommand output:\ntest result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n";

        // Build only (no tests).
        let s1 = [
            init_event(r"D:\wt", "request-review"),
            write_file_steps(1)[0].clone(),
            write_file_steps(1)[1].clone(),
            run_command_steps(2, "cargo build --frozen", Some(false), Some(build_ok))[0].clone(),
            run_command_steps(2, "cargo build --frozen", Some(false), Some(build_ok))[1].clone(),
            result_event("Built successfully."),
        ]
        .join("\n");
        let ev1 = extract_engineering_verification(&s1);
        assert_eq!(
            ev1.state,
            EngineeringVerificationState::FailedOrInconclusive
        );
        assert_eq!(ev1.reason, "tests_not_observed");

        // Stale verification: file edited AFTER cargo test succeeded.
        let s2 = [
            init_event(r"D:\wt", "request-review"),
            write_file_steps(1)[0].clone(),
            write_file_steps(1)[1].clone(),
            run_command_steps(2, "cargo test --frozen", Some(false), Some(test_ok))[0].clone(),
            run_command_steps(2, "cargo test --frozen", Some(false), Some(test_ok))[1].clone(),
            write_file_steps(3)[0].clone(),
            write_file_steps(3)[1].clone(),
            result_event("Tweaked file after tests."),
        ]
        .join("\n");
        let ev2 = extract_engineering_verification(&s2);
        assert_eq!(
            ev2.state,
            EngineeringVerificationState::FailedOrInconclusive
        );
        assert_eq!(ev2.reason, "verification_stale_after_edit");

        // Zero tests passed (filtered out).
        let zero_tests = "Duration: 1s\nCommand exited with code 0.\n\nCommand output:\nrunning 0 tests\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out\n";
        let s3 = [
            init_event(r"D:\wt", "request-review"),
            write_file_steps(1)[0].clone(),
            write_file_steps(1)[1].clone(),
            run_command_steps(
                2,
                "cargo test --frozen --lib nope",
                Some(false),
                Some(zero_tests),
            )[0]
            .clone(),
            run_command_steps(
                2,
                "cargo test --frozen --lib nope",
                Some(false),
                Some(zero_tests),
            )[1]
            .clone(),
            result_event("cargo test exited 0."),
        ]
        .join("\n");
        let ev3 = extract_engineering_verification(&s3);
        assert_eq!(
            ev3.state,
            EngineeringVerificationState::FailedOrInconclusive
        );
        assert_eq!(ev3.reason, "zero_tests_passed");

        // Missing output on run_command.
        let s4 = [
            init_event(r"D:\wt", "request-review"),
            write_file_steps(1)[0].clone(),
            write_file_steps(1)[1].clone(),
            run_command_steps(2, "cargo test --frozen", Some(false), None)[0].clone(),
            run_command_steps(2, "cargo test --frozen", Some(false), None)[1].clone(),
            result_event("Ran cargo test."),
        ]
        .join("\n");
        let ev4 = extract_engineering_verification(&s4);
        assert_eq!(
            ev4.state,
            EngineeringVerificationState::FailedOrInconclusive
        );
        assert_eq!(ev4.reason, "missing_command_output");
    }

    #[test]
    fn m37c_existing_validation_errors_remain_failures() {
        let fx = LocalWorktreeFixture::new("val-err");
        let req = parse_worktree_request(
            json!({
                "worktree": fx.worktree.to_str().unwrap(),
                "prompt": "edit src/lib.rs",
                "allowed": ["src/lib.rs"],
                "timeout_secs": 60
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        let origin = OriginBinding::resolve(Some(ORIGIN_UUID)).unwrap();
        let run_id = generate_unique_run_id().unwrap();

        let report = execute_worktree_with_deps(
            &fx.store_base,
            &origin,
            run_id.clone(),
            &req,
            TEST_MODEL,
            |cwd, _, _| {
                fs::write(cwd.join("src").join("lib.rs"), "pub fn v() -> u32 { 2 }\n").unwrap();
                let mut lines = vec![init_event(cwd.to_str().unwrap(), "auto")];
                lines.extend(write_file_steps(1));
                lines.push(result_event("Edited file."));
                Ok(lines.join("\n"))
            },
            |_| TransportObservation::CleanExit,
        )
        .unwrap();

        assert_eq!(report.delivery_outcome, DeliveryOutcome::Failure);
        let grant = claim_handoff(&fx.store_base, origin.context(), &run_id).unwrap();
        let ev =
            load_review_evidence(&fx.store_base, origin.context(), &grant.claim_receipt).unwrap();
        let UntrustedDeliveryEvidence::Development(dev) = ev.untrusted_evidence else {
            panic!("expected development delivery");
        };
        assert!(dev.proposal.is_none());
        assert_eq!(dev.failure.as_deref(), Some("provider_binding"));
    }
}
