//! Bounded Windows linked-worktree execution integrated with existing H4 handoff protocol.
use super::{live, trusted_path};
use crate::{
    Digest, HandoffStartReport, HostError, RunId, STORE_DIR_NAME, compute_sha256_digest,
    development::{
        self, FAILURE_DETAILS_SCHEMA, FailureDetails, Job, MAX_ANSWER, MAX_FAILURE_OFFENDING_PATHS,
        MAX_PROMPT, MonitorLaunchSpec, Proposal, WorkerFailure,
    },
    execution::{CapturedTurn, ExecutionError, extract_validated_init_session},
    git_worktree::{
        GitCommandRunner, GitIgnoredEvidence, GitWorktreeIdentity, RealReadOnlyGitRunner,
        query_git_status, verify_git_linked_identity,
        verify_git_snapshot_equivalence_with_baseline_ignored,
    },
    monitor::{
        MonitorActor, MonitorStage, extract_safe_workspace_label, is_valid_task_code,
        is_valid_task_title,
    },
    monitor_storage::MonitorLiveSink,
    observation::{NativeObservationSummary, extract_native_observation},
    trusted::{OriginBinding, TransportObservation, VerifiedQueueRequest},
};
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf, Prefix};

pub const WORKTREE_TASK_SCHEMA: &str = "pairtern.worktree.task.v1";
pub const WORKTREE_SUMMARY_SCHEMA_V1: &str = "pairtern.worktree.summary.v1";
pub const WORKTREE_SUMMARY_SCHEMA_V2: &str = "pairtern.worktree.summary.v2";
pub const WORKTREE_SUMMARY_SCHEMA: &str = WORKTREE_SUMMARY_SCHEMA_V2;
pub const CHECK_UTF8_NONEMPTY_NO_NUL: &str = "changed_files_utf8_nonempty_no_nul";
pub const CHECK_WORKTREE_STABLE: &str = "worktree_snapshot_stable";
pub const CHECK_GIT_LINKED_EQUIVALENT: &str = "git_linked_worktree_equivalent";

const LOCKS_DIR_NAME: &str = "locks";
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

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "con", "prn", "aux", "nul", "clock$", "conin$", "conout$", "com0", "com1", "com2", "com3",
    "com4", "com5", "com6", "com7", "com8", "com9", "lpt0", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5",
    "lpt6", "lpt7", "lpt8", "lpt9",
];

fn deserialize_present_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    String::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeRequest {
    pub worktree: String,
    pub prompt: String,
    pub allowed: Vec<String>,
    pub timeout_secs: u64,
    pub task_code: Option<String>,
    pub task_title: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWorktreeRequest {
    worktree: String,
    prompt: String,
    allowed: Vec<String>,
    timeout_secs: u64,
    #[serde(default, deserialize_with = "deserialize_present_string")]
    task_code: Option<String>,
    #[serde(default, deserialize_with = "deserialize_present_string")]
    task_title: Option<String>,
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
    pub git_identity: Option<GitWorktreeIdentity>,
    pub baseline_ignored: GitIgnoredEvidence,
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

/// Historical v1 worktree summary kept readable for backward compatibility with existing records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyWorktreeDeliverySummaryV1 {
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
    pub engineering_verification: Option<serde_json::Value>,
}

/// Version 2 worktree delivery summary carrying bounded, redacted native observation facts
/// without inferring or claiming final verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreeDeliverySummary {
    pub schema: String,
    pub worktree: String,
    pub session: String,
    pub model: String,
    pub baseline_digest: String,
    pub after_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_oid: Option<String>,
    pub allowed: Vec<String>,
    pub changes: Vec<ChangedFileSummary>,
    pub checks: Vec<CheckSummary>,
    pub note: String,
    pub native_observation: NativeObservationSummary,
}

/// Version-aware parser output keeping historical v1 summaries readable alongside v2 summaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedWorktreeSummary {
    V1(LegacyWorktreeDeliverySummaryV1),
    V2(WorktreeDeliverySummary),
}

/// Parses either a historical `pairtern.worktree.summary.v1` record or a new
/// `pairtern.worktree.summary.v2` record strictly without duplicate keys.
pub fn parse_worktree_summary(json: &str) -> Result<ParsedWorktreeSummary, &'static str> {
    let trimmed = json.trim_start_matches([' ', '\t', '\r', '\n']);
    if !trimmed.starts_with('{') {
        return Err("invalid_summary");
    }
    let mut dup_de = serde_json::Deserializer::from_str(json);
    NoDupKeysJsonSeed
        .deserialize(&mut dup_de)
        .map_err(|_| "invalid_summary")?;
    dup_de.end().map_err(|_| "invalid_summary")?;

    let raw: serde_json::Value = serde_json::from_str(json).map_err(|_| "invalid_summary")?;
    let schema = raw
        .get("schema")
        .and_then(serde_json::Value::as_str)
        .ok_or("invalid_summary")?;
    match schema {
        WORKTREE_SUMMARY_SCHEMA_V1 => serde_json::from_str::<LegacyWorktreeDeliverySummaryV1>(json)
            .map(ParsedWorktreeSummary::V1)
            .map_err(|_| "invalid_summary"),
        WORKTREE_SUMMARY_SCHEMA_V2 => serde_json::from_str::<WorktreeDeliverySummary>(json)
            .map(ParsedWorktreeSummary::V2)
            .map_err(|_| "invalid_summary"),
        _ => Err("unsupported_summary_schema"),
    }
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

    if let Some(code) = raw.task_code.as_deref()
        && !is_valid_task_code(code)
    {
        return Err("invalid_request");
    }
    if let Some(title) = raw.task_title.as_deref()
        && !is_valid_task_title(title)
    {
        return Err("invalid_request");
    }

    let req = WorktreeRequest {
        worktree: raw.worktree,
        prompt: raw.prompt,
        allowed,
        timeout_secs: raw.timeout_secs,
        task_code: raw.task_code,
        task_title: raw.task_title,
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

fn ancestor_dirs_lower<'a>(paths: impl IntoIterator<Item = &'a str>) -> BTreeSet<String> {
    let mut dirs = BTreeSet::new();
    for path in paths {
        let mut cur = path;
        while let Some(pos) = cur.rfind('/') {
            cur = &cur[..pos];
            if !cur.is_empty() {
                dirs.insert(cur.to_ascii_lowercase());
            }
        }
    }
    dirs
}

fn collect_snapshot_files(
    wt_canon: &Path,
) -> Result<(BTreeMap<String, String>, Digest), &'static str> {
    collect_snapshot_files_with_ignored(wt_canon, None, None)
}

fn collect_snapshot_files_with_ignored(
    wt_canon: &Path,
    ignored: Option<&GitIgnoredEvidence>,
    must_visit_dirs: Option<&BTreeSet<String>>,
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
                if let Some(ign) = ignored
                    && ign.is_ignored_dir(&rel)
                    && must_visit_dirs.is_none_or(|mv| !mv.contains(&rel.to_ascii_lowercase()))
                {
                    continue;
                }
                if depth + 1 > MAX_SNAPSHOT_DEPTH {
                    return Err("worktree_limit_exceeded");
                }
                stack.push((entry_path, rel, depth + 1));
            } else if meta.is_file() {
                if let Some(ign) = ignored
                    && ign.is_ignored_file(&rel)
                {
                    continue;
                }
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
/// with a valid `.git` file `gitdir` pointer, and captures its baseline SHA-256 snapshot.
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
        git_identity: None,
        baseline_ignored: GitIgnoredEvidence::default(),
    })
}

/// Verifies a clean, real linked Git worktree using trusted fixed read-only Git plus
/// independent bounded filesystem hashing (required for new production worktree runs).
pub fn verify_clean_linked_worktree_with_git(
    base: &Path,
    worktree: &Path,
    git_runner: &dyn GitCommandRunner,
) -> Result<VerifiedWorktree, &'static str> {
    let base_canon = canonicalize_local_dir(base)?;
    let wt_canon = canonicalize_local_dir(worktree)?;
    if paths_overlap(&base_canon, &wt_canon) {
        return Err("worktree_overlap");
    }
    let wt_str = wt_canon.to_str().ok_or("worktree_invalid")?.to_string();
    let identity = verify_git_linked_identity(git_runner, &wt_canon, &base_canon)?;
    let status = query_git_status(git_runner, &wt_canon)?;
    if !status.is_clean() {
        return Err("worktree_dirty");
    }
    let baseline_ignored = if status.has_ignore_rule_activity() {
        GitIgnoredEvidence::default()
    } else {
        GitIgnoredEvidence::from_status(&status)
    };
    let (files, digest) =
        collect_snapshot_files_with_ignored(&wt_canon, Some(&baseline_ignored), None)?;
    Ok(VerifiedWorktree {
        canonical_cwd: wt_canon,
        canonical_cwd_str: wt_str,
        canonical_gitdir: identity.canonical_git_dir.clone(),
        baseline: WorktreeSnapshot {
            files,
            digest,
            git_file_digest: identity.git_file_digest.clone(),
        },
        git_identity: Some(identity),
        baseline_ignored,
    })
}

/// Exclusive per-worktree lock held inside `<store_base>/.pairtern/locks/` (never inside the
/// worktree or `.git`) so concurrent production runs cannot share the same linked tree.
struct WorktreeLockGuard {
    lock_path: PathBuf,
}

impl WorktreeLockGuard {
    fn acquire(base_canon: &Path, wt_canon: &Path) -> Result<Self, &'static str> {
        let store_dir = base_canon.join(STORE_DIR_NAME);
        ensure_non_reparse_dir(&store_dir)?;
        let locks_dir = store_dir.join(LOCKS_DIR_NAME);
        ensure_non_reparse_dir(&locks_dir)?;

        let wt_key = normalized_components(wt_canon)
            .ok_or("worktree_invalid")?
            .join("/");
        let digest = compute_sha256_digest(wt_key.as_bytes());
        let hex_prefix = digest
            .as_str()
            .strip_prefix("sha256:")
            .unwrap_or(digest.as_str());
        let lock_path = locks_dir.join(format!("wt-{}.lock", &hex_prefix[..32]));

        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(_file) => Ok(Self { lock_path }),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Err("worktree_busy"),
            Err(_) => Err("worktree_lock_failed"),
        }
    }
}

impl Drop for WorktreeLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.lock_path);
    }
}

fn ensure_non_reparse_dir(path: &Path) -> Result<(), &'static str> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_reparse_or_symlink(&meta) || !meta.is_dir() {
                return Err("worktree_lock_failed");
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            match fs::create_dir(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(_) => return Err("worktree_lock_failed"),
            }
            let meta = fs::symlink_metadata(path).map_err(|_| "worktree_lock_failed")?;
            if is_reparse_or_symlink(&meta) || !meta.is_dir() {
                return Err("worktree_lock_failed");
            }
            Ok(())
        }
        Err(_) => Err("worktree_lock_failed"),
    }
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
    text.push_str("Constraints: never query or modify accounts, logins, subscriptions, billing, or quota; never authorize, request, forward, or perform any new spending, paid fallback, or purchases; if approval, permission, or payment is required, stop without retrying.\n");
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
        ExecutionError::ConflictingControlRequest { .. } => "control_request_rejected",
        ExecutionError::EmptyChangedPaths => "no_changes",
        ExecutionError::ChangedPathOutOfScope => "out_of_scope_change",
        ExecutionError::FailedCheck { .. } => "content_check_failed",
        _ => "assessment_failed",
    }
}

fn bound_offending_paths(paths: impl IntoIterator<Item = String>) -> (Vec<String>, bool) {
    let unique: BTreeSet<String> = paths.into_iter().collect();
    let truncated = unique.len() > MAX_FAILURE_OFFENDING_PATHS;
    let bounded = unique
        .into_iter()
        .take(MAX_FAILURE_OFFENDING_PATHS)
        .collect();
    (bounded, truncated)
}

#[allow(clippy::too_many_arguments)]
fn make_worker_failure(
    code: &'static str,
    stage: &'static str,
    validated_session: Option<String>,
    offending_paths: Vec<String>,
    offending_paths_truncated: bool,
    baseline_digest: &Digest,
    observed_digest: Option<&Digest>,
    incomplete: bool,
    detail_code: Option<&'static str>,
) -> WorkerFailure {
    WorkerFailure {
        code,
        details: Some(Box::new(FailureDetails {
            schema: FAILURE_DETAILS_SCHEMA.to_string(),
            stage: stage.to_string(),
            validated_session,
            offending_paths,
            offending_paths_truncated,
            baseline_digest: Some(baseline_digest.as_str().to_string()),
            observed_digest: observed_digest.map(|d| d.as_str().to_string()),
            incomplete,
            detail_code: detail_code.map(str::to_string),
        })),
    }
}

/// Runs the bound worktree handoff with injected capture and transport closures
/// (snapshot-only offline test helper).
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
    execute_worktree_bound_inner(
        base,
        origin,
        run_id,
        verified,
        req,
        canonical_task_prompt,
        worker_prompt,
        model,
        None,
        None,
        move |cwd, prompt, timeout, _live_sink| {
            capture(cwd, prompt, timeout)
                .map(|ndjson| (ndjson, 0u64))
                .map_err(|code| (code, None))
        },
        send,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn run_worktree_worker_pipeline<C>(
    base_canon: &Path,
    origin_thread: &str,
    verified: &VerifiedWorktree,
    req: &WorktreeRequest,
    worker_prompt: &str,
    model: &str,
    git_runner: Option<&dyn GitCommandRunner>,
    capture: C,
) -> Result<Proposal, WorkerFailure>
where
    C: FnOnce(&Path, &str, u64) -> Result<(String, u64), (&'static str, Option<String>)>,
{
    run_worktree_worker_pipeline_monitored(
        base_canon,
        origin_thread,
        verified,
        req,
        worker_prompt,
        model,
        git_runner,
        None,
        move |cwd, prompt, timeout, _sink| capture(cwd, prompt, timeout),
    )
}

#[allow(clippy::too_many_arguments)]
fn run_worktree_worker_pipeline_monitored<C>(
    base_canon: &Path,
    origin_thread: &str,
    verified: &VerifiedWorktree,
    req: &WorktreeRequest,
    worker_prompt: &str,
    model: &str,
    git_runner: Option<&dyn GitCommandRunner>,
    live_sink: Option<MonitorLiveSink>,
    capture: C,
) -> Result<Proposal, WorkerFailure>
where
    C: FnOnce(
        &Path,
        &str,
        u64,
        Option<MonitorLiveSink>,
    ) -> Result<(String, u64), (&'static str, Option<String>)>,
{
    let allowed_set: BTreeSet<&str> = req.allowed.iter().map(String::as_str).collect();
    // Confirm baseline did not drift before invoking the worker.
    let (pre_gitdir, pre_git_digest) =
        verify_worktree_git_file(&verified.canonical_cwd, base_canon).map_err(|_| {
            make_worker_failure(
                "worktree_git_changed",
                "prelaunch_recheck",
                None,
                Vec::new(),
                false,
                &verified.baseline.digest,
                None,
                true,
                Some("git_pointer_changed"),
            )
        })?;
    if pre_gitdir != verified.canonical_gitdir
        || pre_git_digest != verified.baseline.git_file_digest
    {
        return Err(make_worker_failure(
            "worktree_git_changed",
            "prelaunch_recheck",
            None,
            Vec::new(),
            false,
            &verified.baseline.digest,
            None,
            true,
            Some("git_pointer_changed"),
        ));
    }
    let pre_ignored =
        if let (Some(runner), Some(expected_git)) = (git_runner, verified.git_identity.as_ref()) {
            let pre_id = verify_git_linked_identity(runner, &verified.canonical_cwd, base_canon)
                .map_err(|code| {
                    make_worker_failure(
                        code,
                        "prelaunch_recheck",
                        None,
                        Vec::new(),
                        false,
                        &verified.baseline.digest,
                        None,
                        true,
                        Some("git_identity_drift"),
                    )
                })?;
            if pre_id != *expected_git {
                return Err(make_worker_failure(
                    "worktree_git_changed",
                    "prelaunch_recheck",
                    None,
                    Vec::new(),
                    false,
                    &verified.baseline.digest,
                    None,
                    true,
                    Some("git_head_or_admin_changed"),
                ));
            }
            let pre_status = query_git_status(runner, &verified.canonical_cwd).map_err(|code| {
                make_worker_failure(
                    code,
                    "prelaunch_recheck",
                    None,
                    Vec::new(),
                    false,
                    &verified.baseline.digest,
                    None,
                    true,
                    Some("git_status_failed"),
                )
            })?;
            if !pre_status.is_clean() {
                let (paths, trunc) = bound_offending_paths(pre_status.all_visible_paths);
                return Err(make_worker_failure(
                    "worktree_dirty",
                    "prelaunch_recheck",
                    None,
                    paths,
                    trunc,
                    &verified.baseline.digest,
                    None,
                    true,
                    Some("baseline_not_clean"),
                ));
            }
            if pre_status.has_ignore_rule_activity() {
                Some(verified.baseline_ignored.clone())
            } else {
                Some(GitIgnoredEvidence::from_status(&pre_status))
            }
        } else {
            None
        };
    let baseline_must_visit =
        ancestor_dirs_lower(verified.baseline.files.keys().map(String::as_str));
    let (pre_files, pre_digest) = collect_snapshot_files_with_ignored(
        &verified.canonical_cwd,
        pre_ignored.as_ref(),
        pre_ignored.as_ref().map(|_| &baseline_must_visit),
    )
    .map_err(|code| {
        make_worker_failure(
            code,
            "prelaunch_recheck",
            None,
            Vec::new(),
            false,
            &verified.baseline.digest,
            None,
            true,
            Some("snapshot_failed"),
        )
    })?;
    if pre_files != verified.baseline.files || pre_digest != verified.baseline.digest {
        return Err(make_worker_failure(
            "worktree_unstable",
            "prelaunch_recheck",
            None,
            Vec::new(),
            false,
            &verified.baseline.digest,
            Some(&pre_digest),
            true,
            Some("baseline_drifted"),
        ));
    }

    // Execute exactly one bounded capture from the approved canonical worktree cwd.
    let (captured_ndjson, stderr_bytes) = capture(
        &verified.canonical_cwd,
        worker_prompt,
        req.timeout_secs,
        live_sink.clone(),
    )
    .map_err(|(code, validated_session)| {
        make_worker_failure(
            code,
            "capture",
            validated_session,
            Vec::new(),
            false,
            &verified.baseline.digest,
            None,
            true,
            Some(code),
        )
    })?;

    if let Some(sink) = live_sink.as_ref() {
        sink.try_advance_stage(MonitorStage::VerifyingWorktree);
    }

    let turn = CapturedTurn::parse(model, &verified.canonical_cwd_str, &captured_ndjson).map_err(
        |err| {
            let code = map_execution_error(err);
            let validated_session = extract_validated_init_session(
                &captured_ndjson,
                model,
                &verified.canonical_cwd_str,
            )
            .map(|s| s.as_str().to_string());
            make_worker_failure(
                code,
                "stream_validation",
                validated_session,
                Vec::new(),
                false,
                &verified.baseline.digest,
                None,
                true,
                Some(code),
            )
        },
    )?;
    let session_str = turn.session().as_str().to_string();

    // Verify linked .git pointer and admin guards were not modified during execution.
    let (post_gitdir, post_git_digest) =
        verify_worktree_git_file(&verified.canonical_cwd, base_canon).map_err(|_| {
            make_worker_failure(
                "worktree_git_changed",
                "git_verification",
                Some(session_str.clone()),
                Vec::new(),
                false,
                &verified.baseline.digest,
                None,
                true,
                Some("git_pointer_changed"),
            )
        })?;
    if post_gitdir != verified.canonical_gitdir
        || post_git_digest != verified.baseline.git_file_digest
    {
        return Err(make_worker_failure(
            "worktree_git_changed",
            "git_verification",
            Some(session_str.clone()),
            Vec::new(),
            false,
            &verified.baseline.digest,
            None,
            true,
            Some("git_pointer_changed"),
        ));
    }

    let post_git_status =
        if let (Some(runner), Some(expected_git)) = (git_runner, verified.git_identity.as_ref()) {
            let post_id = verify_git_linked_identity(runner, &verified.canonical_cwd, base_canon)
                .map_err(|code| {
                make_worker_failure(
                    code,
                    "git_verification",
                    Some(session_str.clone()),
                    Vec::new(),
                    false,
                    &verified.baseline.digest,
                    None,
                    true,
                    Some("git_identity_drift"),
                )
            })?;
            if post_id != *expected_git {
                return Err(make_worker_failure(
                    "worktree_git_changed",
                    "git_verification",
                    Some(session_str.clone()),
                    Vec::new(),
                    false,
                    &verified.baseline.digest,
                    None,
                    true,
                    Some("git_head_or_admin_changed"),
                ));
            }
            let st = query_git_status(runner, &verified.canonical_cwd).map_err(|code| {
                make_worker_failure(
                    code,
                    "git_verification",
                    Some(session_str.clone()),
                    Vec::new(),
                    false,
                    &verified.baseline.digest,
                    None,
                    true,
                    Some("git_status_failed"),
                )
            })?;
            Some(st)
        } else {
            None
        };

    // Collect independent after snapshot, skipping only paths positively proven ignored
    // by trusted read-only Git under unchanged rules (conservative full walk otherwise).
    let post_ignored = post_git_status.as_ref().map(|git_st| {
        if git_st.has_ignore_rule_activity() {
            verified.baseline_ignored.clone()
        } else {
            GitIgnoredEvidence::from_status(git_st)
        }
    });
    let after_must_visit = post_git_status.as_ref().map(|git_st| {
        ancestor_dirs_lower(
            verified
                .baseline
                .files
                .keys()
                .chain(git_st.all_visible_paths.iter())
                .map(String::as_str),
        )
    });
    let (after_files, after_digest) = collect_snapshot_files_with_ignored(
        &verified.canonical_cwd,
        post_ignored.as_ref(),
        after_must_visit.as_ref(),
    )
    .map_err(|code| {
        make_worker_failure(
            code,
            "snapshot_after",
            Some(session_str.clone()),
            Vec::new(),
            false,
            &verified.baseline.digest,
            None,
            true,
            Some(code),
        )
    })?;

    if let Some(ref git_st) = post_git_status {
        verify_git_snapshot_equivalence_with_baseline_ignored(
            &verified.baseline.files,
            &after_files,
            git_st,
            &allowed_set,
            Some(&verified.baseline_ignored),
        )
        .map_err(|eq_err| {
            make_worker_failure(
                eq_err.code,
                "git_verification",
                Some(session_str.clone()),
                eq_err.offending_paths,
                eq_err.offending_paths_truncated,
                &verified.baseline.digest,
                Some(&after_digest),
                eq_err.incomplete,
                Some(eq_err.detail_code),
            )
        })?;
    }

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
        return Err(make_worker_failure(
            "no_changes",
            "scope_check",
            Some(session_str),
            Vec::new(),
            false,
            &verified.baseline.digest,
            Some(&after_digest),
            false,
            Some("no_file_changes_detected"),
        ));
    }

    let mut oos_paths = Vec::new();
    for (path, _) in &added {
        if !allowed_set.contains(path.as_str()) {
            oos_paths.push(path.clone());
        }
    }
    for (path, _, _) in &modified {
        if !allowed_set.contains(path.as_str()) {
            oos_paths.push(path.clone());
        }
    }
    for (path, _) in &deleted {
        if !allowed_set.contains(path.as_str()) {
            oos_paths.push(path.clone());
        }
    }
    if !oos_paths.is_empty() {
        let (bounded, trunc) = bound_offending_paths(oos_paths);
        return Err(make_worker_failure(
            "out_of_scope_change",
            "scope_check",
            Some(session_str),
            bounded,
            trunc,
            &verified.baseline.digest,
            Some(&after_digest),
            false,
            Some("unapproved_path_changed"),
        ));
    }
    if !deleted.is_empty() {
        let (bounded, trunc) = bound_offending_paths(deleted.into_iter().map(|(p, _)| p));
        return Err(make_worker_failure(
            "deletions_not_allowed",
            "scope_check",
            Some(session_str),
            bounded,
            trunc,
            &verified.baseline.digest,
            Some(&after_digest),
            false,
            Some("file_deleted"),
        ));
    }

    // Build sorted list of changed files and run independent content checks.
    let mut changes: Vec<ChangedFileSummary> = Vec::with_capacity(added.len() + modified.len());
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
        verify_changed_file_content(&verified.canonical_cwd, &change.path, &change.after_sha256)
            .map_err(|code| {
                make_worker_failure(
                    code,
                    "content_check",
                    Some(session_str.clone()),
                    vec![change.path.clone()],
                    false,
                    &verified.baseline.digest,
                    Some(&after_digest),
                    code != "content_check_failed",
                    Some(code),
                )
            })?;
    }

    // Recheck worktree snapshot and Git stability after independent content checks.
    let (recheck_gitdir, recheck_git_digest) =
        verify_worktree_git_file(&verified.canonical_cwd, base_canon).map_err(|_| {
            make_worker_failure(
                "worktree_git_changed",
                "stability_recheck",
                Some(session_str.clone()),
                Vec::new(),
                false,
                &verified.baseline.digest,
                Some(&after_digest),
                true,
                Some("git_pointer_changed"),
            )
        })?;
    if recheck_gitdir != verified.canonical_gitdir
        || recheck_git_digest != verified.baseline.git_file_digest
    {
        return Err(make_worker_failure(
            "worktree_git_changed",
            "stability_recheck",
            Some(session_str.clone()),
            Vec::new(),
            false,
            &verified.baseline.digest,
            Some(&after_digest),
            true,
            Some("git_pointer_changed"),
        ));
    }
    if let (Some(runner), Some(expected_git), Some(prev_git_st)) = (
        git_runner,
        verified.git_identity.as_ref(),
        post_git_status.as_ref(),
    ) {
        let recheck_id = verify_git_linked_identity(runner, &verified.canonical_cwd, base_canon)
            .map_err(|code| {
                make_worker_failure(
                    code,
                    "stability_recheck",
                    Some(session_str.clone()),
                    Vec::new(),
                    false,
                    &verified.baseline.digest,
                    Some(&after_digest),
                    true,
                    Some("git_identity_drift"),
                )
            })?;
        if recheck_id != *expected_git {
            return Err(make_worker_failure(
                "worktree_git_changed",
                "stability_recheck",
                Some(session_str.clone()),
                Vec::new(),
                false,
                &verified.baseline.digest,
                Some(&after_digest),
                true,
                Some("git_head_or_admin_changed"),
            ));
        }
        let recheck_git_st = query_git_status(runner, &verified.canonical_cwd).map_err(|code| {
            make_worker_failure(
                code,
                "stability_recheck",
                Some(session_str.clone()),
                Vec::new(),
                false,
                &verified.baseline.digest,
                Some(&after_digest),
                true,
                Some("git_status_failed"),
            )
        })?;
        if recheck_git_st != *prev_git_st {
            return Err(make_worker_failure(
                "worktree_unstable",
                "stability_recheck",
                Some(session_str.clone()),
                Vec::new(),
                false,
                &verified.baseline.digest,
                Some(&after_digest),
                true,
                Some("git_status_drifted"),
            ));
        }
    }

    let (recheck_files, recheck_digest) = collect_snapshot_files_with_ignored(
        &verified.canonical_cwd,
        post_ignored.as_ref(),
        after_must_visit.as_ref(),
    )
    .map_err(|code| {
        make_worker_failure(
            code,
            "stability_recheck",
            Some(session_str.clone()),
            Vec::new(),
            false,
            &verified.baseline.digest,
            Some(&after_digest),
            true,
            Some(code),
        )
    })?;
    if recheck_files != after_files || recheck_digest != after_digest {
        return Err(make_worker_failure(
            "worktree_unstable",
            "stability_recheck",
            Some(session_str),
            Vec::new(),
            false,
            &verified.baseline.digest,
            Some(&recheck_digest),
            true,
            Some("snapshot_drifted"),
        ));
    }

    let allowed_refs: Vec<&str> = req.allowed.iter().map(String::as_str).collect();
    let changed_refs: Vec<&str> = changes.iter().map(|c| c.path.as_str()).collect();
    let mut required_checks = vec![CHECK_UTF8_NONEMPTY_NO_NUL, CHECK_WORKTREE_STABLE];
    let mut observed_checks = vec![(CHECK_UTF8_NONEMPTY_NO_NUL, 0), (CHECK_WORKTREE_STABLE, 0)];
    let mut summary_checks = vec![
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
    ];
    if post_git_status.is_some() {
        required_checks.push(CHECK_GIT_LINKED_EQUIVALENT);
        observed_checks.push((CHECK_GIT_LINKED_EQUIVALENT, 0));
        summary_checks.push(CheckSummary {
            name: CHECK_GIT_LINKED_EQUIVALENT.to_string(),
            exit_code: 0,
            passed: true,
        });
    }

    turn.assess(
        development::TASK,
        origin_thread,
        &allowed_refs,
        &changed_refs,
        &required_checks,
        &observed_checks,
    )
    .map_err(|err| {
        let code = map_execution_error(err);
        make_worker_failure(
            code,
            "assessment",
            Some(session_str.clone()),
            Vec::new(),
            false,
            &verified.baseline.digest,
            Some(&after_digest),
            false,
            Some(code),
        )
    })?;

    let native_observation =
        extract_native_observation(&captured_ndjson, turn.metadata(), stderr_bytes);

    let summary = WorktreeDeliverySummary {
                schema: WORKTREE_SUMMARY_SCHEMA_V2.to_string(),
                worktree: verified.canonical_cwd_str.clone(),
                session: session_str.clone(),
                model: model.to_string(),
                baseline_digest: verified.baseline.digest.as_str().to_string(),
                after_digest: after_digest.as_str().to_string(),
                head_oid: verified.git_identity.as_ref().map(|g| g.head_oid.clone()),
                allowed: req.allowed.clone(),
                changes,
                checks: summary_checks,
                note: "Host-generated untrusted worktree summary (v2); built-in checks verify file integrity and linked-worktree equivalence only. native_observation records bounded, redacted native stream facts and makes no claim of final verification (independent_proof=false). Review the worktree diff and run independent verification before accepting.".to_string(),
                native_observation,
            };
    let summary_json = serde_json::to_string(&summary).map_err(|_| {
        make_worker_failure(
            "summary_too_large",
            "summary_encoding",
            Some(session_str.clone()),
            Vec::new(),
            false,
            &verified.baseline.digest,
            Some(&after_digest),
            true,
            Some("summary_serialization_failed"),
        )
    })?;
    if summary_json.len() > MAX_ANSWER {
        return Err(make_worker_failure(
            "summary_too_large",
            "summary_encoding",
            Some(session_str),
            Vec::new(),
            false,
            &verified.baseline.digest,
            Some(&after_digest),
            true,
            Some("summary_exceeds_max_answer"),
        ));
    }

    Ok(Proposal {
        text: summary_json,
        model: model.to_string(),
        total_tokens: extract_total_tokens(&captured_ndjson),
    })
}

#[allow(clippy::too_many_arguments)]
fn execute_worktree_bound_inner<C, S>(
    base: &Path,
    origin: &OriginBinding,
    run_id: RunId,
    verified: &VerifiedWorktree,
    req: &WorktreeRequest,
    canonical_task_prompt: &str,
    worker_prompt: &str,
    model: &str,
    git_runner: Option<&dyn GitCommandRunner>,
    on_run_created: Option<development::OnRunCreatedHook>,
    capture: C,
    send: S,
) -> Result<HandoffStartReport, &'static str>
where
    C: FnOnce(
        &Path,
        &str,
        u64,
        Option<MonitorLiveSink>,
    ) -> Result<(String, u64), (&'static str, Option<String>)>,
    S: FnOnce(VerifiedQueueRequest) -> TransportObservation,
{
    let base_canon = canonicalize_local_dir(base)?;
    let _lock = WorktreeLockGuard::acquire(&base_canon, &verified.canonical_cwd)?;
    let origin_thread = origin.context().origin_thread_id().as_str().to_string();

    let monitor = MonitorLaunchSpec {
        mode: "worktree".to_string(),
        orchestrator: MonitorActor::sanitized("codex", "Codex", None),
        executor: MonitorActor::sanitized("gemini", "Gemini", Some(model)),
        workspace_label: extract_safe_workspace_label(&verified.canonical_cwd),
        task_code: req.task_code.clone(),
        task_title: req.task_title.clone(),
        allowed: Some(req.allowed.clone()),
        timeout_secs: Some(req.timeout_secs),
        line_parser: Some(live::parse_agy_live_event),
        session_config: None,
        session_hooks: None,
        on_run_created,
    };

    let job = Job::MonitoredLiveDetailed {
        prompt: canonical_task_prompt,
        monitor,
        worker: Box::new(move |_persisted_task, live_sink| {
            run_worktree_worker_pipeline_monitored(
                &base_canon,
                &origin_thread,
                verified,
                req,
                worker_prompt,
                model,
                git_runner,
                live_sink,
                capture,
            )
        }),
    };

    development::start_bound(base, origin, run_id, job, send)
        .map_err(|_| "handoff_interrupted_check_pending")
}

/// Offline helper that validates the linked worktree via filesystem snapshot, binds the canonical
/// task prompt, and executes one bounded worktree handoff using injected capture and transport.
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

/// Offline helper that validates the linked worktree via filesystem snapshot, binds the canonical
/// task prompt, and executes one bounded worktree handoff using injected capture, transport,
/// and an optional post-`create_run` callback invoked before the worker begins.
#[allow(clippy::too_many_arguments)]
pub fn execute_worktree_with_deps_and_on_run_created<C, S, R>(
    base: &Path,
    origin: &OriginBinding,
    run_id: RunId,
    req: &WorktreeRequest,
    model: &str,
    on_run_created: Option<R>,
    capture: C,
    send: S,
) -> Result<HandoffStartReport, &'static str>
where
    C: FnOnce(&Path, &str, u64) -> Result<String, &'static str>,
    S: FnOnce(VerifiedQueueRequest) -> TransportObservation,
    R: FnOnce(&Path) + Send + 'static,
{
    let verified = verify_linked_worktree(base, Path::new(&req.worktree))?;
    verify_allowed_paths_in_worktree(&verified.canonical_cwd, &req.allowed)?;
    let canonical_task_prompt = build_canonical_task_prompt(&verified, req)?;
    let worker_prompt = build_worker_prompt(&verified.canonical_cwd_str, req)?;
    execute_worktree_bound_inner(
        base,
        origin,
        run_id,
        &verified,
        req,
        &canonical_task_prompt,
        &worker_prompt,
        model,
        None,
        on_run_created.map(|cb| Box::new(cb) as development::OnRunCreatedHook),
        move |cwd, prompt, timeout, _live_sink| {
            capture(cwd, prompt, timeout)
                .map(|ndjson| (ndjson, 0u64))
                .map_err(|code| (code, None))
        },
        send,
    )
}

/// Offline helper that exercises the full production read-only Git identity, clean baseline,
/// equivalence, and bounded failure-detail path using an injected `GitCommandRunner`.
#[allow(clippy::too_many_arguments)]
pub fn execute_worktree_with_git_deps<C, S>(
    base: &Path,
    origin: &OriginBinding,
    run_id: RunId,
    req: &WorktreeRequest,
    model: &str,
    git_runner: &dyn GitCommandRunner,
    capture: C,
    send: S,
) -> Result<HandoffStartReport, &'static str>
where
    C: FnOnce(&Path, &str, u64) -> Result<(String, u64), (&'static str, Option<String>)>,
    S: FnOnce(VerifiedQueueRequest) -> TransportObservation,
{
    let verified =
        verify_clean_linked_worktree_with_git(base, Path::new(&req.worktree), git_runner)?;
    verify_allowed_paths_in_worktree(&verified.canonical_cwd, &req.allowed)?;
    let canonical_task_prompt = build_canonical_task_prompt(&verified, req)?;
    let worker_prompt = build_worker_prompt(&verified.canonical_cwd_str, req)?;
    execute_worktree_bound_inner(
        base,
        origin,
        run_id,
        &verified,
        req,
        &canonical_task_prompt,
        &worker_prompt,
        model,
        Some(git_runner),
        None,
        move |cwd, prompt, timeout, _live_sink| capture(cwd, prompt, timeout),
        send,
    )
}

/// Production Windows entrypoint for `pairtern handoff worktree`.
///
/// Resolves `CODEX_THREAD_ID` from host environment only, verifies live profile pins/context/
/// version (never querying login/account/usage/quota/models), verifies a clean exclusive real
/// linked Git worktree via trusted fixed read-only Git plus bounded filesystem snapshot, reserves
/// the run exclusively, runs `capture_agy` once, verifies Git/snapshot equivalence and content
/// checks, and delivers the host-generated v2 JSON summary via existing `NativeTransport`.
pub fn run_worktree(
    base: &Path,
    req: &WorktreeRequest,
) -> Result<HandoffStartReport, &'static str> {
    run_worktree_with_store_registration(base, req, false)
}

pub fn run_worktree_with_store_registration(
    base: &Path,
    req: &WorktreeRequest,
    register_known_store: bool,
) -> Result<HandoffStartReport, &'static str> {
    let raw = match env::var_os("CODEX_THREAD_ID") {
        None => return Err("origin_missing"),
        Some(v) => v.into_string().map_err(|_| "origin_invalid")?,
    };
    let origin = OriginBinding::resolve(Some(raw.as_str())).map_err(|err| match err {
        HostError::MissingSessionUuid => "origin_missing",
        _ => "origin_invalid",
    })?;

    let wt_canon = canonicalize_local_dir(Path::new(&req.worktree))?;
    let base_canon = canonicalize_local_dir(base)?;
    if paths_overlap(&base_canon, &wt_canon) {
        return Err("worktree_overlap");
    }
    let run_id = crate::workflow::generate_run_id("dev").map_err(|_| "run_id")?;

    live::run_with_live_profile(Some(&wt_canon), &run_id, |profile_ctx, send| {
        let process_cwd = env::current_dir().ok();
        let git_runner =
            RealReadOnlyGitRunner::resolve(profile_ctx.git_pin, &wt_canon, process_cwd.as_deref())?;
        let verified = verify_clean_linked_worktree_with_git(&base_canon, &wt_canon, &git_runner)?;
        verify_allowed_paths_in_worktree(&verified.canonical_cwd, &req.allowed)?;
        let canonical_task_prompt = build_canonical_task_prompt(&verified, req)?;
        let worker_prompt = build_worker_prompt(&verified.canonical_cwd_str, req)?;
        let on_run_created = if register_known_store {
            Some(Box::new(|store_base: &Path| {
                crate::monitor_stores::spawn_register_known_store_for_current_user(store_base);
            }) as development::OnRunCreatedHook)
        } else {
            None
        };

        execute_worktree_bound_inner(
            &base_canon,
            &origin,
            run_id.clone(),
            &verified,
            req,
            &canonical_task_prompt,
            &worker_prompt,
            live::MODEL,
            Some(&git_runner),
            on_run_created,
            |cwd, prompt, timeout, live_sink| {
                live::capture_agy_with_meta(
                    profile_ctx.agy_exe,
                    profile_ctx.agy_sha512,
                    cwd,
                    prompt,
                    timeout,
                    live_sink,
                )
                .map(|out| (out.ndjson, out.stderr_bytes))
                .map_err(|err| (err.code, err.validated_session))
            },
            send,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::StreamMetadataCounts;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    const AGY_SESSION_UUID: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    const TEST_MODEL: &str = "gemini-4-neon-high";
    static LOCK_SEQ: AtomicU64 = AtomicU64::new(1);

    #[test]
    fn worker_prompt_embeds_no_account_management_and_no_new_spending_constraints() {
        let req = WorktreeRequest {
            worktree: r"D:\wt\linked".to_string(),
            prompt: "Update src/lib.rs".to_string(),
            allowed: vec!["src/lib.rs".to_string()],
            timeout_secs: 120,
            task_code: None,
            task_title: None,
        };
        let prompt = build_worker_prompt(r"D:\wt\linked", &req).unwrap();
        let lower = prompt.to_ascii_lowercase();
        assert!(lower.contains("never query or modify accounts"));
        assert!(lower.contains("new spending"));
        assert!(lower.contains("paid fallback"));
        assert!(lower.contains("stop without retrying"));
        assert!(prompt.contains("- src/lib.rs"));
    }

    #[test]
    fn historical_v1_and_new_v2_worktree_summaries_both_parse_strictly() {
        let v1_json = json!({
            "schema": WORKTREE_SUMMARY_SCHEMA_V1,
            "worktree": r"D:\wt",
            "session": AGY_SESSION_UUID,
            "model": TEST_MODEL,
            "baseline_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
            "after_digest": "sha256:1111111111111111111111111111111111111111111111111111111111111111",
            "allowed": ["src/lib.rs"],
            "changes": [],
            "checks": [],
            "note": "legacy v1",
            "engineering_verification": {
                "state": "file_delivery_only",
                "independent_proof": false
            }
        })
        .to_string();
        match parse_worktree_summary(&v1_json).expect("v1 must remain readable") {
            ParsedWorktreeSummary::V1(v1) => {
                assert_eq!(v1.schema, WORKTREE_SUMMARY_SCHEMA_V1);
                assert!(v1.engineering_verification.is_some());
            }
            ParsedWorktreeSummary::V2(_) => panic!("expected V1"),
        }

        let obs = extract_native_observation("", StreamMetadataCounts::default(), 0);
        let v2 = WorktreeDeliverySummary {
            schema: WORKTREE_SUMMARY_SCHEMA_V2.to_string(),
            worktree: r"D:\wt".to_string(),
            session: AGY_SESSION_UUID.to_string(),
            model: TEST_MODEL.to_string(),
            baseline_digest:
                "sha256:0000000000000000000000000000000000000000000000000000000000000000"
                    .to_string(),
            after_digest: "sha256:1111111111111111111111111111111111111111111111111111111111111111"
                .to_string(),
            head_oid: Some("0123456789abcdef0123456789abcdef01234567".to_string()),
            allowed: vec!["src/lib.rs".to_string()],
            changes: vec![],
            checks: vec![],
            note: "v2 facts".to_string(),
            native_observation: obs,
        };
        let v2_json = serde_json::to_string(&v2).unwrap();
        match parse_worktree_summary(&v2_json).expect("v2 must parse") {
            ParsedWorktreeSummary::V2(parsed) => {
                assert_eq!(parsed.schema, WORKTREE_SUMMARY_SCHEMA_V2);
                assert!(!parsed.native_observation.claims_final_verification);
                assert!(!parsed.native_observation.independent_proof);
            }
            ParsedWorktreeSummary::V1(_) => panic!("expected V2"),
        }

        // Duplicate keys and unknown schemas rejected.
        assert!(
            parse_worktree_summary(&v2_json.replace("\"schema\":", "\"schema\":\"x\",\"schema\":"))
                .is_err()
        );
        assert_eq!(
            parse_worktree_summary(
                &v2_json.replace(WORKTREE_SUMMARY_SCHEMA_V2, "pairtern.worktree.summary.v99")
            ),
            Err("unsupported_summary_schema")
        );
    }

    #[test]
    fn exclusive_worktree_lock_blocks_second_holder_and_releases_on_drop() {
        let seq = LOCK_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = env::temp_dir().join(format!("pairtern-wt-lock-{}-{seq}", std::process::id()));
        let base = root.join("store");
        let wt = root.join("wt");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&wt).unwrap();

        {
            let _guard = WorktreeLockGuard::acquire(&base, &wt).expect("first lock succeeds");
            assert_eq!(
                WorktreeLockGuard::acquire(&base, &wt).err(),
                Some("worktree_busy")
            );
        }
        // Released on Drop, so subsequent run can acquire cleanly.
        let _guard2 = WorktreeLockGuard::acquire(&base, &wt).expect("second lock after drop");
        drop(_guard2);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn snapshot_skips_git_ignored_caches_without_weakening_same_length_stability_or_gitignore() {
        let seq = LOCK_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = env::temp_dir().join(format!("pairtern-wt-ign-{}-{seq}", std::process::id()));
        let wt = root.join("wt");
        fs::create_dir_all(wt.join("src")).unwrap();
        fs::create_dir_all(wt.join("__pycache__")).unwrap();
        fs::write(wt.join(".gitignore"), "__pycache__/\n").unwrap();
        fs::write(wt.join("src").join("lib.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();
        fs::write(
            wt.join("__pycache__").join("unit.pyc"),
            b"\x00\xff\xfeignored-binary",
        )
        .unwrap();

        let ignored = GitIgnoredEvidence {
            dirs: BTreeSet::from(["__pycache__".to_string()]),
            files: BTreeSet::new(),
        };
        let (files1, digest1) =
            collect_snapshot_files_with_ignored(&wt, Some(&ignored), None).unwrap();
        assert!(files1.contains_key("src/lib.rs"));
        assert!(files1.contains_key(".gitignore"));
        assert!(
            !files1.keys().any(|k| k.starts_with("__pycache__/")),
            "ignored cache directory must not be hashed into snapshot"
        );

        // Mutating ignored cache does not alter snapshot digest.
        fs::write(
            wt.join("__pycache__").join("unit.pyc"),
            b"\x00\xaa\xbbchanged-cache",
        )
        .unwrap();
        let (files2, digest2) =
            collect_snapshot_files_with_ignored(&wt, Some(&ignored), None).unwrap();
        assert_eq!(files1, files2);
        assert_eq!(digest1, digest2);

        // Same-path, same-length edit on a visible file MUST change SHA-256 & snapshot digest.
        fs::write(wt.join("src").join("lib.rs"), "pub fn v() -> u32 { 2 }\n").unwrap();
        let (files3, digest3) =
            collect_snapshot_files_with_ignored(&wt, Some(&ignored), None).unwrap();
        assert_ne!(files1["src/lib.rs"], files3["src/lib.rs"]);
        assert_ne!(digest1, digest3);

        // Conservative fallback (ignored = None) hashes __pycache__/unit.pyc.
        let (fallback_files, _) = collect_snapshot_files(&wt).unwrap();
        assert!(fallback_files.contains_key("__pycache__/unit.pyc"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn worker_pipeline_enforces_p0b_ignored_outputs_rule_drift_and_same_length_stability() {
        use crate::git_worktree::{
            GIT_REV_PARSE_ARGS, GIT_STATUS_PORCELAIN_ARGS, GIT_WORKTREE_LIST_ARGS, GitCommandOutput,
        };
        use std::sync::{Arc, Mutex};

        const HEAD_OID: &str = "0123456789abcdef0123456789abcdef01234567";

        struct ScriptedGit {
            rev_parse: Vec<u8>,
            wt_list: Vec<u8>,
            status: Arc<Mutex<Vec<u8>>>,
            status_calls: Arc<AtomicU64>,
            on_fourth_status: Option<Box<dyn Fn() + Send + Sync>>,
        }

        impl GitCommandRunner for ScriptedGit {
            fn run_readonly(
                &self,
                _wt: &Path,
                args: &[&str],
            ) -> Result<GitCommandOutput, &'static str> {
                if args == GIT_REV_PARSE_ARGS {
                    Ok(GitCommandOutput {
                        exit_code: 0,
                        stdout: self.rev_parse.clone(),
                        stderr_len: 0,
                    })
                } else if args == GIT_WORKTREE_LIST_ARGS {
                    Ok(GitCommandOutput {
                        exit_code: 0,
                        stdout: self.wt_list.clone(),
                        stderr_len: 0,
                    })
                } else if args == GIT_STATUS_PORCELAIN_ARGS {
                    let n = self.status_calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 4
                        && let Some(cb) = &self.on_fourth_status
                    {
                        cb();
                    }
                    Ok(GitCommandOutput {
                        exit_code: 0,
                        stdout: self.status.lock().unwrap().clone(),
                        stderr_len: 0,
                    })
                } else {
                    Err("unexpected_git_subcommand")
                }
            }
        }

        let make_fixture = |label: &str| {
            let seq = LOCK_SEQ.fetch_add(1, Ordering::Relaxed);
            let root = env::temp_dir().join(format!(
                "pairtern-pipe-{label}-{}-{seq}",
                std::process::id()
            ));
            let store = root.join("store");
            let main_wt = root.join("main");
            let common = main_wt.join(".git");
            let gitdir = common.join("worktrees").join("wt1");
            let wt = root.join("linked");
            fs::create_dir_all(&store).unwrap();
            fs::create_dir_all(common.join("info")).unwrap();
            fs::create_dir_all(&gitdir).unwrap();
            fs::create_dir_all(wt.join("src")).unwrap();
            fs::write(
                wt.join(".git"),
                format!("gitdir: {}\n", gitdir.to_str().unwrap().replace('\\', "/")),
            )
            .unwrap();
            fs::write(
                gitdir.join("gitdir"),
                format!("{}\n", wt.join(".git").to_str().unwrap().replace('\\', "/")),
            )
            .unwrap();
            fs::write(gitdir.join("commondir"), "../..\n").unwrap();
            fs::write(gitdir.join("HEAD"), format!("{HEAD_OID}\n")).unwrap();
            fs::write(common.join("info").join("exclude"), "# base\n").unwrap();
            fs::write(wt.join("src").join("lib.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();

            let rev = format!(
                "{}\n{}\n{}\ntrue\nfalse\n{HEAD_OID}\n",
                wt.display(),
                gitdir.display(),
                common.display()
            )
            .into_bytes();
            let list = format!(
                "worktree {}\nHEAD {HEAD_OID}\n\nworktree {}\nHEAD {HEAD_OID}\n",
                main_wt.display(),
                wt.display()
            )
            .into_bytes();
            (root, store, common, gitdir, wt, rev, list)
        };

        let ok_stream = |cwd: &Path, perm: &str, result_obj: serde_json::Value| {
            format!(
                "{}\n{}\n",
                json!({
                    "event": "init",
                    "conversation_id": AGY_SESSION_UUID,
                    "init": {
                        "model": TEST_MODEL,
                        "permission_mode": perm,
                        "cwd": cwd.to_str().unwrap()
                    }
                }),
                json!({
                    "event": "result",
                    "conversation_id": AGY_SESSION_UUID,
                    "result": result_obj
                })
            )
        };

        // 1. P0-B counterexample inside result fails with control_request_rejected and no retry.
        {
            let (root, store, _common, _gitdir, wt, rev, list) = make_fixture("p0b");
            let status = Arc::new(Mutex::new(Vec::new()));
            let runner = ScriptedGit {
                rev_parse: rev,
                wt_list: list,
                status: Arc::clone(&status),
                status_calls: Arc::new(AtomicU64::new(0)),
                on_fourth_status: None,
            };
            let verified = verify_clean_linked_worktree_with_git(&store, &wt, &runner).unwrap();
            let req = WorktreeRequest {
                worktree: wt.to_str().unwrap().to_string(),
                prompt: "Edit src/lib.rs".to_string(),
                allowed: vec!["src/lib.rs".to_string()],
                timeout_secs: 60,
                task_code: None,
                task_title: None,
            };
            let calls = AtomicU64::new(0);
            let err = run_worktree_worker_pipeline(
                &canonicalize_local_dir(&store).unwrap(),
                "origin-thread-1",
                &verified,
                &req,
                "prompt",
                TEST_MODEL,
                Some(&runner),
                |cwd, _, _| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    fs::write(cwd.join("src").join("lib.rs"), "pub fn v() -> u32 { 2 }\n").unwrap();
                    *status.lock().unwrap() = b" M src/lib.rs\0".to_vec();
                    Ok((
                        ok_stream(
                            cwd,
                            "request-review",
                            json!({
                                "conversation_id": AGY_SESSION_UUID,
                                "status": "SUCCESS",
                                "response": "done",
                                "payment": { "confirmation_required": true },
                                "approval_request": true
                            }),
                        ),
                        0,
                    ))
                },
            )
            .expect_err("P0-B counterexample must fail");
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert_eq!(err.code, "control_request_rejected");
            assert_eq!(
                err.details.as_ref().unwrap().validated_session.as_deref(),
                Some(AGY_SESSION_UUID)
            );
            let _ = fs::remove_dir_all(&root);
        }

        // 2. Reinstated m37c: permission_mode "auto" despite valid file edit -> provider_binding.
        {
            let (root, store, _common, _gitdir, wt, rev, list) = make_fixture("m37c");
            let status = Arc::new(Mutex::new(Vec::new()));
            let runner = ScriptedGit {
                rev_parse: rev,
                wt_list: list,
                status: Arc::clone(&status),
                status_calls: Arc::new(AtomicU64::new(0)),
                on_fourth_status: None,
            };
            let verified = verify_clean_linked_worktree_with_git(&store, &wt, &runner).unwrap();
            let req = WorktreeRequest {
                worktree: wt.to_str().unwrap().to_string(),
                prompt: "Edit src/lib.rs".to_string(),
                allowed: vec!["src/lib.rs".to_string()],
                timeout_secs: 60,
                task_code: None,
                task_title: None,
            };
            let err = run_worktree_worker_pipeline(
                &canonicalize_local_dir(&store).unwrap(),
                "origin-thread-1",
                &verified,
                &req,
                "prompt",
                TEST_MODEL,
                Some(&runner),
                |cwd, _, _| {
                    fs::write(cwd.join("src").join("lib.rs"), "pub fn v() -> u32 { 2 }\n").unwrap();
                    *status.lock().unwrap() = b" M src/lib.rs\0".to_vec();
                    Ok((
                        ok_stream(
                            cwd,
                            "auto",
                            json!({
                                "conversation_id": AGY_SESSION_UUID,
                                "status": "SUCCESS",
                                "response": "done"
                            }),
                        ),
                        0,
                    ))
                },
            )
            .expect_err("auto permission_mode must fail");
            assert_eq!(err.code, "provider_binding");
            assert!(err.details.as_ref().unwrap().validated_session.is_none());
            let _ = fs::remove_dir_all(&root);
        }

        // 3. Git-ignored __pycache__/unit.pyc alongside allowed src/lib.rs succeeds without counting cache.
        {
            let (root, store, _common, _gitdir, wt, rev, list) = make_fixture("ign-ok");
            let status = Arc::new(Mutex::new(Vec::new()));
            let runner = ScriptedGit {
                rev_parse: rev,
                wt_list: list,
                status: Arc::clone(&status),
                status_calls: Arc::new(AtomicU64::new(0)),
                on_fourth_status: None,
            };
            let verified = verify_clean_linked_worktree_with_git(&store, &wt, &runner).unwrap();
            let req = WorktreeRequest {
                worktree: wt.to_str().unwrap().to_string(),
                prompt: "Edit src/lib.rs".to_string(),
                allowed: vec!["src/lib.rs".to_string()],
                timeout_secs: 60,
                task_code: None,
                task_title: None,
            };
            let prop = run_worktree_worker_pipeline(
                &canonicalize_local_dir(&store).unwrap(),
                "origin-thread-1",
                &verified,
                &req,
                "prompt",
                TEST_MODEL,
                Some(&runner),
                |cwd, _, _| {
                    fs::write(cwd.join("src").join("lib.rs"), "pub fn v() -> u32 { 2 }\n").unwrap();
                    fs::create_dir_all(cwd.join("__pycache__")).unwrap();
                    fs::write(cwd.join("__pycache__").join("unit.pyc"), b"\x00\xff\x01").unwrap();
                    *status.lock().unwrap() = b" M src/lib.rs\0!! __pycache__/\0".to_vec();
                    Ok((
                        ok_stream(
                            cwd,
                            "request-review",
                            json!({
                                "conversation_id": AGY_SESSION_UUID,
                                "status": "SUCCESS",
                                "response": "Updated billing comment; 0 errors."
                            }),
                        ),
                        9,
                    ))
                },
            )
            .unwrap_or_else(|e| {
                panic!(
                    "ignored cache alongside allowed change must succeed: {}",
                    e.code
                )
            });
            let summary: WorktreeDeliverySummary = serde_json::from_str(&prop.text).unwrap();
            assert_eq!(summary.changes.len(), 1);
            assert_eq!(summary.changes[0].path, "src/lib.rs");
            let _ = fs::remove_dir_all(&root);
        }

        // 4. Nested .gitignore rule drift hiding src/sneaky.rs fails with ignore_rules_hid_files.
        {
            let (root, store, _common, _gitdir, wt, rev, list) = make_fixture("drift");
            let status = Arc::new(Mutex::new(Vec::new()));
            let runner = ScriptedGit {
                rev_parse: rev,
                wt_list: list,
                status: Arc::clone(&status),
                status_calls: Arc::new(AtomicU64::new(0)),
                on_fourth_status: None,
            };
            let verified = verify_clean_linked_worktree_with_git(&store, &wt, &runner).unwrap();
            let req = WorktreeRequest {
                worktree: wt.to_str().unwrap().to_string(),
                prompt: "Edit src/lib.rs".to_string(),
                allowed: vec!["src/lib.rs".to_string(), "src/.gitignore".to_string()],
                timeout_secs: 60,
                task_code: None,
                task_title: None,
            };
            let err = run_worktree_worker_pipeline(
                &canonicalize_local_dir(&store).unwrap(),
                "origin-thread-1",
                &verified,
                &req,
                "prompt",
                TEST_MODEL,
                Some(&runner),
                |cwd, _, _| {
                    fs::write(cwd.join("src").join("lib.rs"), "pub fn v() -> u32 { 2 }\n").unwrap();
                    fs::write(cwd.join("src").join(".gitignore"), "sneaky.rs\n").unwrap();
                    fs::write(cwd.join("src").join("sneaky.rs"), "pub fn s() {}\n").unwrap();
                    *status.lock().unwrap() =
                        b" M src/lib.rs\0?? src/.gitignore\0!! src/sneaky.rs\0".to_vec();
                    Ok((
                        ok_stream(
                            cwd,
                            "request-review",
                            json!({
                                "conversation_id": AGY_SESSION_UUID,
                                "status": "SUCCESS",
                                "response": "done"
                            }),
                        ),
                        0,
                    ))
                },
            )
            .expect_err("nested .gitignore hiding file must fail");
            assert_eq!(err.code, "worktree_git_mismatch");
            let det = err.details.unwrap();
            assert_eq!(det.detail_code.as_deref(), Some("ignore_rules_hid_files"));
            assert!(det.offending_paths.contains(&"src/sneaky.rs".to_string()));
            let _ = fs::remove_dir_all(&root);
        }

        // 5. Admin config.worktree drift fails with worktree_git_changed.
        {
            let (root, store, _common, gitdir, wt, rev, list) = make_fixture("admin");
            let status = Arc::new(Mutex::new(Vec::new()));
            let runner = ScriptedGit {
                rev_parse: rev,
                wt_list: list,
                status: Arc::clone(&status),
                status_calls: Arc::new(AtomicU64::new(0)),
                on_fourth_status: None,
            };
            let verified = verify_clean_linked_worktree_with_git(&store, &wt, &runner).unwrap();
            let req = WorktreeRequest {
                worktree: wt.to_str().unwrap().to_string(),
                prompt: "Edit src/lib.rs".to_string(),
                allowed: vec!["src/lib.rs".to_string()],
                timeout_secs: 60,
                task_code: None,
                task_title: None,
            };
            let err = run_worktree_worker_pipeline(
                &canonicalize_local_dir(&store).unwrap(),
                "origin-thread-1",
                &verified,
                &req,
                "prompt",
                TEST_MODEL,
                Some(&runner),
                |cwd, _, _| {
                    fs::write(cwd.join("src").join("lib.rs"), "pub fn v() -> u32 { 2 }\n").unwrap();
                    fs::write(gitdir.join("config.worktree"), "[core]\nexcludesFile=x\n").unwrap();
                    *status.lock().unwrap() = b" M src/lib.rs\0".to_vec();
                    Ok((
                        ok_stream(
                            cwd,
                            "request-review",
                            json!({
                                "conversation_id": AGY_SESSION_UUID,
                                "status": "SUCCESS",
                                "response": "done"
                            }),
                        ),
                        0,
                    ))
                },
            )
            .expect_err("config.worktree drift must fail");
            assert_eq!(err.code, "worktree_git_changed");
            assert_eq!(
                err.details.unwrap().detail_code.as_deref(),
                Some("git_head_or_admin_changed")
            );
            let _ = fs::remove_dir_all(&root);
        }

        // 6. Same-path same-length edit during stability_recheck fails with worktree_unstable.
        {
            let (root, store, _common, _gitdir, wt, rev, list) = make_fixture("stable");
            let status = Arc::new(Mutex::new(Vec::new()));
            let lib_path = wt.join("src").join("lib.rs");
            let runner = ScriptedGit {
                rev_parse: rev,
                wt_list: list,
                status: Arc::clone(&status),
                status_calls: Arc::new(AtomicU64::new(0)),
                on_fourth_status: Some(Box::new(move || {
                    // Exact same byte length as "pub fn v() -> u32 { 2 }\n"!
                    fs::write(&lib_path, "pub fn v() -> u32 { 3 }\n").unwrap();
                })),
            };
            let verified = verify_clean_linked_worktree_with_git(&store, &wt, &runner).unwrap();
            let req = WorktreeRequest {
                worktree: wt.to_str().unwrap().to_string(),
                prompt: "Edit src/lib.rs".to_string(),
                allowed: vec!["src/lib.rs".to_string()],
                timeout_secs: 60,
                task_code: None,
                task_title: None,
            };
            let err = run_worktree_worker_pipeline(
                &canonicalize_local_dir(&store).unwrap(),
                "origin-thread-1",
                &verified,
                &req,
                "prompt",
                TEST_MODEL,
                Some(&runner),
                |cwd, _, _| {
                    fs::write(cwd.join("src").join("lib.rs"), "pub fn v() -> u32 { 2 }\n").unwrap();
                    *status.lock().unwrap() = b" M src/lib.rs\0".to_vec();
                    Ok((
                        ok_stream(
                            cwd,
                            "request-review",
                            json!({
                                "conversation_id": AGY_SESSION_UUID,
                                "status": "SUCCESS",
                                "response": "done"
                            }),
                        ),
                        0,
                    ))
                },
            )
            .expect_err("same-path same-length edit during stability recheck must fail");
            assert_eq!(err.code, "worktree_unstable");
            assert_eq!(
                err.details.unwrap().detail_code.as_deref(),
                Some("snapshot_drifted")
            );
            let _ = fs::remove_dir_all(&root);
        }
    }
}
