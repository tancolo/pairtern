//! Trusted fixed read-only Git verification for linked worktrees.
//!
//! Uses only fixed read-only Git invocations with `--no-optional-locks` and
//! `core.fsmonitor=false` (never shell wrappers, never project scripts, never mutating Git
//! subcommands). Cross-checks Git identity and NUL porcelain status against independent
//! bounded filesystem snapshots so ignore-rule tampering cannot hide files.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use sha2::{Digest as _, Sha256};

use crate::{Digest, compute_sha256_digest};

pub const GIT_READONLY_PREFIX_ARGS: &[&str] = &[
    "--no-optional-locks",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.untrackedCache=false",
    "-c",
    "core.quotepath=false",
    "-c",
    "status.submoduleSummary=false",
    "-c",
    "diff.external=",
    "-c",
    "credential.helper=",
];

pub const GIT_REV_PARSE_ARGS: &[&str] = &[
    "rev-parse",
    "--path-format=absolute",
    "--show-toplevel",
    "--git-dir",
    "--git-common-dir",
    "--is-inside-work-tree",
    "--is-bare-repository",
    "--verify",
    "HEAD",
];

pub const GIT_STATUS_PORCELAIN_ARGS: &[&str] = &[
    "status",
    "--porcelain=v1",
    "-z",
    "--untracked-files=all",
    "--ignored=matching",
];

pub const GIT_WORKTREE_LIST_ARGS: &[&str] = &["worktree", "list", "--porcelain"];

const MAX_GIT_META_FILE_BYTES: u64 = 64 * 1024;
const MAX_OFFENDING_PATHS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitCommandOutput {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr_len: usize,
}

/// Injectable runner for fixed read-only Git queries. Production uses `RealReadOnlyGitRunner`;
/// tests inject offline fixtures without mutating any repository.
pub trait GitCommandRunner {
    fn run_readonly(
        &self,
        worktree: &Path,
        subcommand_args: &[&str],
    ) -> Result<GitCommandOutput, &'static str>;
}

/// Builds the exact fixed argument list for a read-only Git invocation.
pub fn build_readonly_git_args<'a>(worktree: &'a str, subcommand_args: &[&'a str]) -> Vec<&'a str> {
    let mut args = Vec::with_capacity(GIT_READONLY_PREFIX_ARGS.len() + 2 + subcommand_args.len());
    args.extend_from_slice(GIT_READONLY_PREFIX_ARGS);
    args.push("-C");
    args.push(worktree);
    args.extend_from_slice(subcommand_args);
    args
}

/// Builds the minimal isolated environment for read-only Git invocations, blocking global/system
/// config, interactive prompts, optional locks, and pagers.
pub fn build_readonly_git_env(system_root: &str) -> Vec<(&'static str, OsString)> {
    let sys = system_root.trim_end_matches(['\\', '/']);
    let path = format!("{sys}\\System32;{sys}");
    vec![
        ("SYSTEMROOT", OsString::from(sys)),
        ("WINDIR", OsString::from(sys)),
        ("PATH", OsString::from(path)),
        ("GIT_CONFIG_NOSYSTEM", OsString::from("1")),
        ("GIT_CONFIG_GLOBAL", OsString::from("NUL")),
        ("GIT_TERMINAL_PROMPT", OsString::from("0")),
        ("GIT_OPTIONAL_LOCKS", OsString::from("0")),
        ("GIT_PAGER", OsString::from("cat")),
        ("LC_ALL", OsString::from("C")),
    ]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitWorktreeIdentity {
    pub canonical_toplevel: PathBuf,
    pub canonical_git_dir: PathBuf,
    pub canonical_common_dir: PathBuf,
    pub head_oid: String,
    pub git_file_digest: Digest,
    pub admin_guard_digest: Digest,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitStatusSummary {
    pub staged_changes: BTreeSet<String>,
    pub unstaged_changes: BTreeSet<String>,
    pub untracked_files: BTreeSet<String>,
    pub deletions: BTreeSet<String>,
    pub renames: Vec<(String, String)>,
    pub copies: Vec<(String, String)>,
    pub conflicts: BTreeSet<String>,
    pub all_visible_paths: BTreeSet<String>,
    pub ignored_files: BTreeSet<String>,
    pub ignored_dirs: BTreeSet<String>,
}

impl GitStatusSummary {
    pub fn is_clean(&self) -> bool {
        self.all_visible_paths.is_empty()
            && self.staged_changes.is_empty()
            && self.unstaged_changes.is_empty()
            && self.untracked_files.is_empty()
            && self.deletions.is_empty()
            && self.renames.is_empty()
            && self.copies.is_empty()
            && self.conflicts.is_empty()
    }

    pub fn has_ignore_rule_activity(&self) -> bool {
        self.all_visible_paths
            .iter()
            .chain(self.ignored_files.iter())
            .any(|p| is_ignore_rule_path(p))
    }
}

/// Positively observed Git-ignored paths reported by fixed read-only
/// `git status --porcelain=v1 -z --untracked-files=all --ignored=matching`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitIgnoredEvidence {
    pub dirs: BTreeSet<String>,
    pub files: BTreeSet<String>,
}

impl GitIgnoredEvidence {
    pub fn from_status(status: &GitStatusSummary) -> Self {
        Self {
            dirs: status.ignored_dirs.clone(),
            files: status.ignored_files.clone(),
        }
    }

    pub fn is_ignored_dir(&self, rel_path: &str) -> bool {
        self.dirs.iter().any(|d| d.eq_ignore_ascii_case(rel_path))
    }

    pub fn is_ignored_file(&self, rel_path: &str) -> bool {
        if is_ignore_rule_path(rel_path) {
            return false;
        }
        if self.files.iter().any(|f| f.eq_ignore_ascii_case(rel_path)) {
            return true;
        }
        self.dirs.iter().any(|d| {
            rel_path.len() > d.len()
                && rel_path.as_bytes().get(d.len()) == Some(&b'/')
                && rel_path[..d.len()].eq_ignore_ascii_case(d)
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeListEntry {
    pub path: PathBuf,
    pub head: Option<String>,
    pub bare: bool,
    pub locked: bool,
    pub prunable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitEquivalenceError {
    pub code: &'static str,
    pub detail_code: &'static str,
    pub offending_paths: Vec<String>,
    pub offending_paths_truncated: bool,
    pub incomplete: bool,
}

pub fn is_ignored_build_artifact_path(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    lower == "target"
        || lower.starts_with("target/")
        || lower == ".local"
        || lower.starts_with(".local/")
}

pub fn is_ignore_rule_path(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    let file_name = lower.rsplit('/').next().unwrap_or(&lower);
    matches!(file_name, ".gitignore" | ".gitattributes" | ".gitmodules")
}

fn is_valid_commit_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64)
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(windows)]
fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    meta.file_type().is_symlink() || (meta.file_attributes() & 0x400 != 0)
}

#[cfg(not(windows))]
fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

fn strip_verbatim_drive(path: PathBuf) -> Result<PathBuf, &'static str> {
    let s = path.to_str().ok_or("worktree_not_linked")?;
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'\\'
        {
            return Ok(PathBuf::from(rest));
        }
        return Err("worktree_not_linked");
    }
    if s.starts_with(r"\\") {
        return Err("worktree_not_linked");
    }
    Ok(path)
}

fn canonicalize_non_reparse_dir(path: &Path) -> Result<PathBuf, &'static str> {
    for anc in path.ancestors() {
        let meta = fs::symlink_metadata(anc).map_err(|_| "worktree_not_linked")?;
        if is_reparse_or_symlink(&meta) {
            return Err("worktree_symlink_rejected");
        }
    }
    let meta = fs::symlink_metadata(path).map_err(|_| "worktree_not_linked")?;
    if is_reparse_or_symlink(&meta) || !meta.is_dir() {
        return Err("worktree_not_linked");
    }
    let canon = strip_verbatim_drive(fs::canonicalize(path).map_err(|_| "worktree_not_linked")?)?;
    for anc in canon.ancestors() {
        let m = fs::symlink_metadata(anc).map_err(|_| "worktree_not_linked")?;
        if is_reparse_or_symlink(&m) {
            return Err("worktree_symlink_rejected");
        }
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

fn paths_equal_ci(a: &Path, b: &Path) -> bool {
    match (normalized_components(a), normalized_components(b)) {
        (Some(ac), Some(bc)) => ac == bc,
        _ => false,
    }
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    let (Some(ac), Some(bc)) = (normalized_components(a), normalized_components(b)) else {
        return true;
    };
    ac.starts_with(&bc) || bc.starts_with(&ac)
}

fn read_bounded_meta_file(path: &Path, err: &'static str) -> Result<Vec<u8>, &'static str> {
    let meta = fs::symlink_metadata(path).map_err(|_| err)?;
    if is_reparse_or_symlink(&meta) || !meta.is_file() || meta.len() > MAX_GIT_META_FILE_BYTES {
        return Err(err);
    }
    let file = File::open(path).map_err(|_| err)?;
    let handle_meta = file.metadata().map_err(|_| err)?;
    if is_reparse_or_symlink(&handle_meta) || !handle_meta.is_file() {
        return Err(err);
    }
    let mut buf = Vec::new();
    file.take(MAX_GIT_META_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|_| err)?;
    if buf.len() as u64 > MAX_GIT_META_FILE_BYTES {
        return Err(err);
    }
    Ok(buf)
}

fn hash_optional_guard_file(
    hasher: &mut Sha256,
    label: &str,
    path: &Path,
) -> Result<(), &'static str> {
    hasher.update(label.as_bytes());
    hasher.update(b"\0");
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_reparse_or_symlink(&meta) || !meta.is_file() {
                return Err("worktree_git_changed");
            }
            let bytes = read_bounded_meta_file(path, "worktree_git_changed")?;
            hasher.update(b"present\0");
            hasher.update(compute_sha256_digest(&bytes).as_str().as_bytes());
            hasher.update(b"\n");
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            hasher.update(b"absent\n");
        }
        Err(_) => return Err("worktree_git_changed"),
    }
    Ok(())
}

/// Computes a deterministic digest over Git worktree admin guard files (`.git`, `HEAD`,
/// `gitdir`, `commondir`, `config`, and `info/exclude`) to detect hidden Git or exclude mutations.
pub fn compute_admin_guard_digest(
    wt_canon: &Path,
    git_dir_canon: &Path,
    common_dir_canon: &Path,
) -> Result<Digest, &'static str> {
    let mut hasher = Sha256::new();
    hasher.update(b"pairtern.git.admin_guard.v1\0");
    hash_optional_guard_file(&mut hasher, "wt.git", &wt_canon.join(".git"))?;
    hash_optional_guard_file(&mut hasher, "gitdir.HEAD", &git_dir_canon.join("HEAD"))?;
    hash_optional_guard_file(&mut hasher, "gitdir.gitdir", &git_dir_canon.join("gitdir"))?;
    hash_optional_guard_file(
        &mut hasher,
        "gitdir.commondir",
        &git_dir_canon.join("commondir"),
    )?;
    hash_optional_guard_file(&mut hasher, "gitdir.config", &git_dir_canon.join("config"))?;
    hash_optional_guard_file(
        &mut hasher,
        "gitdir.config.worktree",
        &git_dir_canon.join("config.worktree"),
    )?;
    hash_optional_guard_file(
        &mut hasher,
        "gitdir.info.exclude",
        &git_dir_canon.join("info").join("exclude"),
    )?;
    hash_optional_guard_file(
        &mut hasher,
        "gitdir.info.attributes",
        &git_dir_canon.join("info").join("attributes"),
    )?;
    hash_optional_guard_file(
        &mut hasher,
        "common.config",
        &common_dir_canon.join("config"),
    )?;
    hash_optional_guard_file(
        &mut hasher,
        "common.info.exclude",
        &common_dir_canon.join("info").join("exclude"),
    )?;
    hash_optional_guard_file(
        &mut hasher,
        "common.info.attributes",
        &common_dir_canon.join("info").join("attributes"),
    )?;
    Digest::new(format!("sha256:{:x}", hasher.finalize())).map_err(|_| "worktree_git_changed")
}

/// Parses the 6-line output of `GIT_REV_PARSE_ARGS`.
pub fn parse_rev_parse_output(
    stdout: &[u8],
) -> Result<(PathBuf, PathBuf, PathBuf, String), &'static str> {
    let text = std::str::from_utf8(stdout).map_err(|_| "git_verification_failed")?;
    let lines: Vec<&str> = text
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() != 6 {
        return Err("git_verification_failed");
    }
    let toplevel = PathBuf::from(lines[0]);
    let git_dir = PathBuf::from(lines[1]);
    let common_dir = PathBuf::from(lines[2]);
    let inside = lines[3];
    let bare = lines[4];
    let head = lines[5];
    if inside != "true" || bare != "false" || !is_valid_commit_oid(head) {
        return Err("worktree_not_linked");
    }
    Ok((toplevel, git_dir, common_dir, head.to_string()))
}

/// Parses `git worktree list --porcelain` output.
pub fn parse_worktree_list_porcelain(
    stdout: &[u8],
) -> Result<Vec<WorktreeListEntry>, &'static str> {
    let text = std::str::from_utf8(stdout).map_err(|_| "git_verification_failed")?;
    let mut entries = Vec::new();
    let mut current: Option<WorktreeListEntry> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            continue;
        }
        if let Some(path_str) = line.strip_prefix("worktree ") {
            if let Some(prev) = current.take() {
                entries.push(prev);
            }
            current = Some(WorktreeListEntry {
                path: PathBuf::from(path_str),
                head: None,
                bare: false,
                locked: false,
                prunable: false,
            });
        } else if let Some(entry) = current.as_mut() {
            if let Some(head) = line.strip_prefix("HEAD ") {
                entry.head = Some(head.to_string());
            } else if line == "bare" {
                entry.bare = true;
            } else if line == "locked" || line.starts_with("locked ") {
                entry.locked = true;
            } else if line == "prunable" || line.starts_with("prunable ") {
                entry.prunable = true;
            }
        }
    }
    if let Some(entry) = current {
        entries.push(entry);
    }
    Ok(entries)
}

fn validate_porcelain_rel_path(path: &str) -> Result<String, &'static str> {
    if path.is_empty()
        || path.contains('\0')
        || path.contains('\\')
        || path.contains(':')
        || path.starts_with('/')
    {
        return Err("git_verification_failed");
    }
    let normalized = path.trim_end_matches('/');
    if normalized.is_empty() {
        return Err("git_verification_failed");
    }
    for seg in normalized.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err("git_verification_failed");
        }
    }
    Ok(normalized.to_string())
}

/// Parses `git status --porcelain=v1 -z --untracked-files=all` bytes into structured visible
/// changes (staged, unstaged, untracked/new, deletions, renames, copies, conflicts), ignoring
/// root `target/` and `.local/` build/cache artifacts.
pub fn parse_porcelain_v1_z(bytes: &[u8]) -> Result<GitStatusSummary, &'static str> {
    let mut summary = GitStatusSummary::default();
    if bytes.is_empty() {
        return Ok(summary);
    }
    if !bytes.ends_with(&[0]) {
        return Err("git_verification_failed");
    }

    let mut tokens = bytes[..bytes.len() - 1].split(|&b| b == 0);
    while let Some(raw_rec) = tokens.next() {
        if raw_rec.len() < 4 || raw_rec[2] != b' ' {
            return Err("git_verification_failed");
        }
        let x = raw_rec[0] as char;
        let y = raw_rec[1] as char;
        let path_str = std::str::from_utf8(&raw_rec[3..]).map_err(|_| "git_verification_failed")?;
        let is_dir_entry = path_str.ends_with('/');
        let path = validate_porcelain_rel_path(path_str)?;

        let has_orig = matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C');
        let orig_path = if has_orig {
            let raw_orig = tokens.next().ok_or("git_verification_failed")?;
            let orig_str = std::str::from_utf8(raw_orig).map_err(|_| "git_verification_failed")?;
            Some(validate_porcelain_rel_path(orig_str)?)
        } else {
            None
        };

        if matches!((x, y), ('!', '!')) {
            if path.split('/').any(|seg| seg.eq_ignore_ascii_case(".git")) {
                return Err("git_verification_failed");
            }
            if is_dir_entry {
                summary.ignored_dirs.insert(path);
            } else {
                summary.ignored_files.insert(path);
            }
            continue;
        }

        // Ignore root build/cache artifacts (`target/...` and `.local/...`) when untracked.
        if is_ignored_build_artifact_path(&path)
            && orig_path
                .as_deref()
                .is_none_or(is_ignored_build_artifact_path)
            && matches!((x, y), ('?', '?'))
        {
            continue;
        }

        let is_conflict = matches!(
            (x, y),
            ('D', 'D')
                | ('A', 'U')
                | ('U', 'D')
                | ('U', 'A')
                | ('D', 'U')
                | ('A', 'A')
                | ('U', 'U')
        );
        if is_conflict {
            summary.conflicts.insert(path.clone());
            summary.all_visible_paths.insert(path);
            continue;
        }

        if x == '?' && y == '?' {
            summary.untracked_files.insert(path.clone());
            summary.all_visible_paths.insert(path);
            continue;
        }

        if x != ' ' && x != '?' {
            summary.staged_changes.insert(path.clone());
        }
        if y != ' ' && y != '?' {
            summary.unstaged_changes.insert(path.clone());
        }
        if x == 'D' || y == 'D' {
            summary.deletions.insert(path.clone());
        }
        if let Some(orig) = orig_path {
            if x == 'R' || y == 'R' {
                summary.renames.push((orig.clone(), path.clone()));
            } else if x == 'C' || y == 'C' {
                summary.copies.push((orig.clone(), path.clone()));
            }
            summary.all_visible_paths.insert(orig);
        }
        summary.all_visible_paths.insert(path);
    }

    Ok(summary)
}

/// Verifies canonical linked Git worktree identity via read-only Git (`rev-parse`,
/// `worktree list --porcelain`) plus direct `.git` / `commondir` / `gitdir` back-pointer checks.
pub fn verify_git_linked_identity(
    runner: &dyn GitCommandRunner,
    wt_canon: &Path,
    base_canon: &Path,
) -> Result<GitWorktreeIdentity, &'static str> {
    let git_file_bytes = read_bounded_meta_file(&wt_canon.join(".git"), "worktree_not_linked")?;
    let git_file_digest = compute_sha256_digest(&git_file_bytes);
    let git_file_text = std::str::from_utf8(&git_file_bytes).map_err(|_| "worktree_not_linked")?;
    let line = git_file_text
        .strip_suffix("\r\n")
        .or_else(|| git_file_text.strip_suffix('\n'))
        .unwrap_or(git_file_text);
    let rest = line.strip_prefix("gitdir:").ok_or("worktree_not_linked")?;
    let target_str = rest.trim_start_matches([' ', '\t']);
    if target_str.is_empty() || target_str != target_str.trim_end() {
        return Err("worktree_not_linked");
    }
    let raw_target = PathBuf::from(target_str);
    let resolved_gitdir = if raw_target.is_absolute() {
        raw_target
    } else {
        wt_canon.join(raw_target)
    };
    let fs_gitdir_canon = canonicalize_non_reparse_dir(&resolved_gitdir)?;

    let out = runner.run_readonly(wt_canon, GIT_REV_PARSE_ARGS)?;
    if out.exit_code != 0 {
        return Err("worktree_not_linked");
    }
    let (rev_toplevel, rev_git_dir, rev_common_dir, head_oid) =
        parse_rev_parse_output(&out.stdout)?;
    let rev_toplevel_canon = canonicalize_non_reparse_dir(&rev_toplevel)?;
    let rev_git_dir_canon = canonicalize_non_reparse_dir(&rev_git_dir)?;
    let rev_common_dir_canon = canonicalize_non_reparse_dir(&rev_common_dir)?;

    if !paths_equal_ci(&rev_toplevel_canon, wt_canon) {
        return Err("worktree_not_linked");
    }
    if !paths_equal_ci(&rev_git_dir_canon, &fs_gitdir_canon) {
        return Err("worktree_not_linked");
    }
    // Linked worktrees MUST have a distinct git_dir separate from git_common_dir.
    if paths_equal_ci(&rev_git_dir_canon, &rev_common_dir_canon) {
        return Err("worktree_not_linked");
    }
    if paths_overlap(&rev_git_dir_canon, wt_canon)
        || paths_overlap(&rev_git_dir_canon, base_canon)
        || paths_overlap(&rev_common_dir_canon, wt_canon)
        || paths_overlap(&rev_common_dir_canon, base_canon)
    {
        return Err("worktree_not_linked");
    }

    // Require real back-pointer `<git_dir>/gitdir` pointing back to `<wt_canon>/.git`.
    let back_bytes =
        read_bounded_meta_file(&rev_git_dir_canon.join("gitdir"), "worktree_not_linked")?;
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
        rev_git_dir_canon.join(raw_back)
    };
    let back_name = resolved_back
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("worktree_not_linked")?;
    if !back_name.eq_ignore_ascii_case(".git") {
        return Err("worktree_not_linked");
    }
    let back_parent = resolved_back.parent().ok_or("worktree_not_linked")?;
    let back_parent_canon = canonicalize_non_reparse_dir(back_parent)?;
    if !paths_equal_ci(&back_parent_canon, wt_canon) {
        return Err("worktree_not_linked");
    }

    // Require `<git_dir>/commondir` pointing to `rev_common_dir_canon`.
    let common_bytes =
        read_bounded_meta_file(&rev_git_dir_canon.join("commondir"), "worktree_not_linked")?;
    let common_text = std::str::from_utf8(&common_bytes).map_err(|_| "worktree_not_linked")?;
    let common_line = common_text
        .strip_suffix("\r\n")
        .or_else(|| common_text.strip_suffix('\n'))
        .unwrap_or(common_text);
    if common_line.is_empty() || common_line.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err("worktree_not_linked");
    }
    let raw_common = PathBuf::from(common_line);
    let resolved_common = if raw_common.is_absolute() {
        raw_common
    } else {
        rev_git_dir_canon.join(raw_common)
    };
    let fs_common_canon = canonicalize_non_reparse_dir(&resolved_common)?;
    if !paths_equal_ci(&fs_common_canon, &rev_common_dir_canon) {
        return Err("worktree_not_linked");
    }

    // Verify `git worktree list --porcelain` lists this worktree as a non-first, non-bare,
    // non-prunable linked entry matching HEAD.
    let list_out = runner.run_readonly(wt_canon, GIT_WORKTREE_LIST_ARGS)?;
    if list_out.exit_code != 0 {
        return Err("git_verification_failed");
    }
    let list_entries = parse_worktree_list_porcelain(&list_out.stdout)?;
    let mut matched_idx = None;
    for (idx, entry) in list_entries.iter().enumerate() {
        if let Ok(entry_canon) = canonicalize_non_reparse_dir(&entry.path)
            && paths_equal_ci(&entry_canon, wt_canon)
        {
            if entry.bare || entry.prunable {
                return Err("worktree_not_linked");
            }
            if entry.head.as_deref() != Some(head_oid.as_str()) {
                return Err("worktree_git_changed");
            }
            matched_idx = Some(idx);
            break;
        }
    }
    // Index 0 in `git worktree list` is always the main worktree; linked worktrees are index >= 1.
    match matched_idx {
        Some(idx) if idx >= 1 => {}
        _ => return Err("worktree_not_linked"),
    }

    let admin_guard_digest =
        compute_admin_guard_digest(wt_canon, &rev_git_dir_canon, &rev_common_dir_canon)?;

    Ok(GitWorktreeIdentity {
        canonical_toplevel: rev_toplevel_canon,
        canonical_git_dir: rev_git_dir_canon,
        canonical_common_dir: rev_common_dir_canon,
        head_oid,
        git_file_digest,
        admin_guard_digest,
    })
}

/// Queries visible changes using fixed read-only `status --porcelain=v1 -z`.
pub fn query_git_status(
    runner: &dyn GitCommandRunner,
    wt_canon: &Path,
) -> Result<GitStatusSummary, &'static str> {
    let out = runner.run_readonly(wt_canon, GIT_STATUS_PORCELAIN_ARGS)?;
    if out.exit_code != 0 {
        return Err("git_verification_failed");
    }
    parse_porcelain_v1_z(&out.stdout)
}

fn bound_paths(paths: BTreeSet<String>) -> (Vec<String>, bool) {
    let truncated = paths.len() > MAX_OFFENDING_PATHS;
    let bounded = paths.into_iter().take(MAX_OFFENDING_PATHS).collect();
    (bounded, truncated)
}

/// Verifies equivalence between independent bounded filesystem snapshot changes and read-only
/// Git porcelain visible changes, rejecting rule changes that hide files, out-of-scope paths,
/// deletions/renames, conflicts, or any Git/filesystem discrepancy.
pub fn verify_git_snapshot_equivalence(
    baseline_files: &BTreeMap<String, String>,
    after_files: &BTreeMap<String, String>,
    git_status: &GitStatusSummary,
    allowed: &BTreeSet<&str>,
) -> Result<(), GitEquivalenceError> {
    verify_git_snapshot_equivalence_with_baseline_ignored(
        baseline_files,
        after_files,
        git_status,
        allowed,
        None,
    )
}

/// Equivalence check that also cross-checks newly ignored paths when ignore rules changed
/// against the pre-turn baseline ignored set.
pub fn verify_git_snapshot_equivalence_with_baseline_ignored(
    baseline_files: &BTreeMap<String, String>,
    after_files: &BTreeMap<String, String>,
    git_status: &GitStatusSummary,
    allowed: &BTreeSet<&str>,
    baseline_ignored: Option<&GitIgnoredEvidence>,
) -> Result<(), GitEquivalenceError> {
    if !git_status.conflicts.is_empty() {
        let (offending_paths, offending_paths_truncated) =
            bound_paths(git_status.conflicts.clone());
        return Err(GitEquivalenceError {
            code: "worktree_git_mismatch",
            detail_code: "git_merge_conflict",
            offending_paths,
            offending_paths_truncated,
            incomplete: true,
        });
    }

    let mut fs_changed: BTreeSet<String> = BTreeSet::new();
    let mut fs_deleted: BTreeSet<String> = BTreeSet::new();
    for (path, before_hash) in baseline_files {
        match after_files.get(path) {
            None => {
                fs_deleted.insert(path.clone());
                fs_changed.insert(path.clone());
            }
            Some(after_hash) if after_hash != before_hash => {
                fs_changed.insert(path.clone());
            }
            Some(_) => {}
        }
    }
    for path in after_files.keys() {
        if !baseline_files.contains_key(path) {
            fs_changed.insert(path.clone());
        }
    }

    // Detect any ignore-rule file mutations (including nested or self-ignored .gitignore)
    // and any filesystem change not visible in Git.
    let mut hidden_from_git: BTreeSet<String> = BTreeSet::new();
    for path in &fs_changed {
        if !git_status.all_visible_paths.contains(path) {
            hidden_from_git.insert(path.clone());
        }
    }
    let mut rule_changes: BTreeSet<String> = BTreeSet::new();
    for path in fs_changed
        .union(&git_status.all_visible_paths)
        .chain(git_status.ignored_files.iter())
    {
        if is_ignore_rule_path(path) {
            rule_changes.insert(path.clone());
        }
    }
    for path in &git_status.ignored_files {
        if is_ignore_rule_path(path) {
            hidden_from_git.insert(path.clone());
        }
    }
    if !rule_changes.is_empty() {
        for path in &git_status.ignored_files {
            if baseline_ignored.is_none_or(|b| !b.is_ignored_file(path)) {
                hidden_from_git.insert(path.clone());
            }
        }
        for dir in &git_status.ignored_dirs {
            if baseline_ignored.is_none_or(|b| !b.is_ignored_dir(dir)) {
                hidden_from_git.insert(dir.clone());
            }
        }
    }
    if !hidden_from_git.is_empty() {
        let detail_code = if !rule_changes.is_empty() {
            "ignore_rules_hid_files"
        } else {
            "git_hidden_or_ignored_change"
        };
        let mut offending = hidden_from_git;
        offending.extend(rule_changes);
        let (offending_paths, offending_paths_truncated) = bound_paths(offending);
        return Err(GitEquivalenceError {
            code: "worktree_git_mismatch",
            detail_code,
            offending_paths,
            offending_paths_truncated,
            incomplete: true,
        });
    }

    // Check scope across union of filesystem changes and Git visible changes.
    let mut out_of_scope: BTreeSet<String> = BTreeSet::new();
    for path in fs_changed.union(&git_status.all_visible_paths) {
        if !allowed.contains(path.as_str()) {
            out_of_scope.insert(path.clone());
        }
    }
    if !out_of_scope.is_empty() {
        let (offending_paths, offending_paths_truncated) = bound_paths(out_of_scope);
        return Err(GitEquivalenceError {
            code: "out_of_scope_change",
            detail_code: "unapproved_path_changed",
            offending_paths,
            offending_paths_truncated,
            incomplete: false,
        });
    }

    // Reject deletions and renames (a rename removes the original path).
    let mut deletions: BTreeSet<String> = fs_deleted;
    deletions.extend(git_status.deletions.iter().cloned());
    for (orig, _dest) in &git_status.renames {
        deletions.insert(orig.clone());
    }
    if !deletions.is_empty() {
        let (offending_paths, offending_paths_truncated) = bound_paths(deletions);
        return Err(GitEquivalenceError {
            code: "deletions_not_allowed",
            detail_code: if git_status.renames.is_empty() {
                "file_deleted"
            } else {
                "file_renamed_or_deleted"
            },
            offending_paths,
            offending_paths_truncated,
            incomplete: false,
        });
    }

    // Check reverse equivalence: any path visible in Git that does not appear in FS snapshot diff
    // (for example, staged-only index mutation or mode-only change).
    let mut git_only: BTreeSet<String> = BTreeSet::new();
    for path in &git_status.all_visible_paths {
        if !fs_changed.contains(path) {
            git_only.insert(path.clone());
        }
    }
    if !git_only.is_empty() {
        let (offending_paths, offending_paths_truncated) = bound_paths(git_only);
        return Err(GitEquivalenceError {
            code: "worktree_git_mismatch",
            detail_code: "git_only_index_or_mode_change",
            offending_paths,
            offending_paths_truncated,
            incomplete: true,
        });
    }

    Ok(())
}

#[cfg(windows)]
pub struct RealReadOnlyGitRunner {
    exe: PathBuf,
    _pin_lock: Option<File>,
}

#[cfg(windows)]
impl RealReadOnlyGitRunner {
    /// Resolves a trusted `git.exe` (either explicitly pinned by path + SHA-256 or from fixed
    /// standard trusted locations / sanitized PATH excluding cwd, worktree, UNC, and reparse paths).
    pub fn resolve(
        pinned: Option<(&Path, &str)>,
        worktree_cwd: &Path,
        process_cwd: Option<&Path>,
    ) -> Result<Self, &'static str> {
        use std::env;
        use std::fs::OpenOptions;
        use std::io;
        use std::os::windows::fs::OpenOptionsExt;

        if let Some((exe, expected_sha256)) = pinned {
            if expected_sha256.len() != 64
                || !expected_sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err("invalid_pin");
            }
            if !is_trusted_git_exe_path(exe) {
                return Err("git_unavailable");
            }
            let mut file = OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(exe)
                .map_err(|_| "git_unavailable")?;
            let meta = file.metadata().map_err(|_| "git_unavailable")?;
            if !meta.is_file() || is_reparse_or_symlink(&meta) {
                return Err("git_unavailable");
            }
            let mut hash = Sha256::new();
            io::copy(&mut file, &mut hash).map_err(|_| "git_unavailable")?;
            if format!("{:x}", hash.finalize()) != expected_sha256 {
                return Err("git_changed");
            }
            return Ok(Self {
                exe: exe.to_path_buf(),
                _pin_lock: Some(file),
            });
        }

        let mut candidates: Vec<PathBuf> = Vec::new();
        for env_key in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(root) = env::var_os(env_key) {
                let base = PathBuf::from(root);
                candidates.push(base.join("Git").join("cmd").join("git.exe"));
                candidates.push(base.join("Git").join("mingw64").join("bin").join("git.exe"));
            }
        }
        if let Some(raw_path) = env::var_os("PATH") {
            for entry in env::split_paths(&raw_path) {
                if !entry.is_absolute()
                    || entry
                        .components()
                        .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
                {
                    continue;
                }
                if paths_overlap(&entry, worktree_cwd) {
                    continue;
                }
                if let Some(pcwd) = process_cwd
                    && paths_equal_ci(&entry, pcwd)
                {
                    continue;
                }
                candidates.push(entry.join("git.exe"));
            }
        }

        for candidate in candidates {
            if !is_trusted_git_exe_path(&candidate) {
                continue;
            }
            if let Ok(file) = OpenOptions::new().read(true).share_mode(1).open(&candidate)
                && let Ok(meta) = file.metadata()
                && meta.is_file()
                && !is_reparse_or_symlink(&meta)
            {
                return Ok(Self {
                    exe: candidate,
                    _pin_lock: Some(file),
                });
            }
        }
        Err("git_unavailable")
    }

    pub fn executable(&self) -> &Path {
        &self.exe
    }
}

#[cfg(windows)]
fn is_trusted_git_exe_path(path: &Path) -> bool {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
    {
        return false;
    }
    if !path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("git.exe"))
    {
        return false;
    }
    path.ancestors()
        .all(|p| fs::symlink_metadata(p).is_ok_and(|m| !is_reparse_or_symlink(&m)))
}

#[cfg(windows)]
impl GitCommandRunner for RealReadOnlyGitRunner {
    fn run_readonly(
        &self,
        worktree: &Path,
        subcommand_args: &[&str],
    ) -> Result<GitCommandOutput, &'static str> {
        use std::env;
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        use std::sync::mpsc::{self, RecvTimeoutError};
        use std::thread;
        use std::time::{Duration, Instant};

        const MAX_STDOUT: u64 = 4 * 1024 * 1024;
        const MAX_STDERR: u64 = 64 * 1024;
        const TIMEOUT: Duration = Duration::from_secs(15);

        let wt_str = worktree.to_str().ok_or("git_verification_failed")?;
        let system_root = env::var("SYSTEMROOT").map_err(|_| "environment_missing")?;
        let args = build_readonly_git_args(wt_str, subcommand_args);
        let env_pairs = build_readonly_git_env(&system_root);

        let mut cmd = Command::new(&self.exe);
        cmd.args(&args)
            .env_clear()
            .creation_flags(0x08000000)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in env_pairs {
            cmd.env(k, v);
        }

        let deadline = Instant::now() + TIMEOUT;
        let mut child = cmd.spawn().map_err(|_| "git_unavailable")?;
        let stdout = child.stdout.take().ok_or("git_verification_failed")?;
        let stderr = child.stderr.take().ok_or("git_verification_failed")?;
        let (tx, rx) = mpsc::channel();

        let drain_bounded = |mut stream: Box<dyn Read + Send>, limit: u64| {
            let mut buf = Vec::new();
            stream
                .by_ref()
                .take(limit + 1)
                .read_to_end(&mut buf)
                .map_err(|_| "git_verification_failed")?;
            if buf.len() as u64 > limit {
                return Err("git_verification_failed");
            }
            Ok(buf)
        };

        let result = (|| {
            let tx_out = tx.clone();
            thread::Builder::new()
                .spawn(move || {
                    let _ = tx_out.send((0u8, drain_bounded(Box::new(stdout), MAX_STDOUT)));
                })
                .map_err(|_| "git_verification_failed")?;
            thread::Builder::new()
                .spawn(move || {
                    let _ = tx.send((1u8, drain_bounded(Box::new(stderr), MAX_STDERR)));
                })
                .map_err(|_| "git_verification_failed")?;

            let mut out_bytes = Vec::new();
            let mut err_len = 0usize;
            for _ in 0..2 {
                let (kind, bytes_res) = rx
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .map_err(|e| match e {
                        RecvTimeoutError::Timeout => "git_timeout",
                        RecvTimeoutError::Disconnected => "git_verification_failed",
                    })?;
                let bytes = bytes_res?;
                if kind == 0 {
                    out_bytes = bytes;
                } else {
                    err_len = bytes.len();
                }
            }

            loop {
                if let Some(status) = child.try_wait().map_err(|_| "git_verification_failed")? {
                    let exit_code = status.code().unwrap_or(-1);
                    return Ok(GitCommandOutput {
                        exit_code,
                        stdout: out_bytes,
                        stderr_len: err_len,
                    });
                }
                if Instant::now() >= deadline {
                    return Err("git_timeout");
                }
                thread::sleep(Duration::from_millis(10));
            }
        })();

        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readonly_git_args_and_env_disable_locks_fsmonitor_and_user_config() {
        let args = build_readonly_git_args(r"D:\wt\linked", GIT_STATUS_PORCELAIN_ARGS);
        assert!(args.contains(&"--no-optional-locks"));
        assert!(args.contains(&"core.fsmonitor=false"));
        assert!(args.contains(&"core.untrackedCache=false"));
        assert!(args.contains(&"core.quotepath=false"));
        assert!(args.contains(&"-C"));
        assert!(args.contains(&r"D:\wt\linked"));
        assert!(args.contains(&"--porcelain=v1"));
        assert!(args.contains(&"-z"));
        assert!(args.contains(&"--ignored=matching"));

        let env_pairs = build_readonly_git_env(r"C:\Windows");
        let map: BTreeMap<&str, String> = env_pairs
            .into_iter()
            .map(|(k, v)| (k, v.into_string().unwrap()))
            .collect();
        assert_eq!(map.get("GIT_CONFIG_NOSYSTEM").unwrap(), "1");
        assert_eq!(map.get("GIT_CONFIG_GLOBAL").unwrap(), "NUL");
        assert_eq!(map.get("GIT_TERMINAL_PROMPT").unwrap(), "0");
        assert_eq!(map.get("GIT_OPTIONAL_LOCKS").unwrap(), "0");
    }

    #[test]
    fn porcelain_v1_z_parses_staged_unstaged_new_rename_delete_and_ignores_build_artifacts() {
        let raw = concat!(
            "M  src/staged.rs\0",
            " M src/unstaged.rs\0",
            "MM src/both.rs\0",
            "?? src/new_file.rs\0",
            "?? target/debug/out.exe\0",
            "?? .local/vendor/crate.rs\0",
            "R  src/renamed_new.rs\0src/renamed_old.rs\0",
            " D src/deleted.rs\0",
        )
        .as_bytes();

        let status = parse_porcelain_v1_z(raw).expect("valid porcelain");
        assert!(!status.is_clean());
        assert!(status.staged_changes.contains("src/staged.rs"));
        assert!(status.staged_changes.contains("src/both.rs"));
        assert!(status.unstaged_changes.contains("src/unstaged.rs"));
        assert!(status.unstaged_changes.contains("src/both.rs"));
        assert!(status.untracked_files.contains("src/new_file.rs"));
        assert!(!status.untracked_files.contains("target/debug/out.exe"));
        assert!(!status.untracked_files.contains(".local/vendor/crate.rs"));
        assert_eq!(
            status.renames,
            vec![(
                "src/renamed_old.rs".to_string(),
                "src/renamed_new.rs".to_string()
            )]
        );
        assert!(status.deletions.contains("src/deleted.rs"));
        assert!(status.all_visible_paths.contains("src/renamed_old.rs"));
        assert!(status.all_visible_paths.contains("src/renamed_new.rs"));
    }

    #[test]
    fn porcelain_v1_z_empty_or_build_artifacts_only_is_clean() {
        assert!(parse_porcelain_v1_z(b"").unwrap().is_clean());
        let artifacts_only = b"?? target/debug/app.exe\0?? .local/offline.toml\0";
        assert!(parse_porcelain_v1_z(artifacts_only).unwrap().is_clean());
    }

    #[test]
    fn equivalence_detects_ignore_rule_hiding_files_and_git_only_index_drift() {
        let baseline = BTreeMap::from([
            ("src/lib.rs".to_string(), "sha256:aaa".to_string()),
            (".gitignore".to_string(), "sha256:bbb".to_string()),
        ]);
        let mut after = baseline.clone();
        after.insert("src/lib.rs".to_string(), "sha256:aaa2".to_string());
        after.insert(".gitignore".to_string(), "sha256:bbb2".to_string());
        after.insert("secret_hidden.rs".to_string(), "sha256:ccc".to_string());

        // Git only reports src/lib.rs and .gitignore because .gitignore hid secret_hidden.rs!
        let git_status = parse_porcelain_v1_z(b" M src/lib.rs\0 M .gitignore\0").unwrap();
        let allowed = BTreeSet::from(["src/lib.rs", ".gitignore"]);

        let err = verify_git_snapshot_equivalence(&baseline, &after, &git_status, &allowed)
            .expect_err("hidden file must fail equivalence");
        assert_eq!(err.code, "worktree_git_mismatch");
        assert_eq!(err.detail_code, "ignore_rules_hid_files");
        assert!(err.incomplete);
        assert!(
            err.offending_paths
                .contains(&"secret_hidden.rs".to_string())
        );

        // Git-only staged/mode change with unchanged filesystem bytes also fails equivalence.
        let unchanged_after = baseline.clone();
        let git_only = parse_porcelain_v1_z(b"M  src/lib.rs\0").unwrap();
        let err2 =
            verify_git_snapshot_equivalence(&baseline, &unchanged_after, &git_only, &allowed)
                .expect_err("git-only index change must fail equivalence");
        assert_eq!(err2.code, "worktree_git_mismatch");
        assert_eq!(err2.detail_code, "git_only_index_or_mode_change");
        assert!(err2.offending_paths.contains(&"src/lib.rs".to_string()));
    }

    #[test]
    fn porcelain_tracks_ignored_entries_and_rejects_self_ignored_rule_files() {
        let raw = concat!(
            " M src/lib.rs\0",
            "!! __pycache__/\0",
            "!! pkg/unit.pyc\0",
            "!! target/\0",
        )
        .as_bytes();
        let st = parse_porcelain_v1_z(raw).expect("valid porcelain with ignored entries");
        assert!(!st.is_clean());
        assert!(st.all_visible_paths.contains("src/lib.rs"));
        assert!(!st.all_visible_paths.contains("__pycache__"));
        assert!(!st.all_visible_paths.contains("pkg/unit.pyc"));
        assert!(st.ignored_dirs.contains("__pycache__"));
        assert!(st.ignored_files.contains("pkg/unit.pyc"));
        assert!(!st.has_ignore_rule_activity());

        // Ignored-only porcelain is clean (never dirty baseline).
        let ignored_only = parse_porcelain_v1_z(b"!! __pycache__/\0!! pkg/unit.pyc\0").unwrap();
        assert!(ignored_only.is_clean());
        assert!(!ignored_only.has_ignore_rule_activity());

        // Ignored evidence matches nested files under ignored dirs, never skips .gitignore.
        let ign = GitIgnoredEvidence::from_status(&st);
        assert!(ign.is_ignored_dir("__pycache__"));
        assert!(ign.is_ignored_file("__pycache__/unit.pyc"));
        assert!(ign.is_ignored_file("pkg/unit.pyc"));
        assert!(!ign.is_ignored_file("hidden.rs"));
        assert!(!ign.is_ignored_file(".gitignore"));
        assert!(!ign.is_ignored_file("__pycache__/.gitignore"));

        // Self-ignoring nested .gitignore is caught immediately.
        let self_ign =
            parse_porcelain_v1_z(b" M src/lib.rs\0!! src/.gitignore\0!! src/secret.rs\0").unwrap();
        assert!(self_ign.has_ignore_rule_activity());
        let baseline = BTreeMap::from([("src/lib.rs".to_string(), "sha256:aaa".to_string())]);
        let after = BTreeMap::from([("src/lib.rs".to_string(), "sha256:aaa2".to_string())]);
        let allowed = BTreeSet::from(["src/lib.rs"]);
        let err = verify_git_snapshot_equivalence_with_baseline_ignored(
            &baseline,
            &after,
            &self_ign,
            &allowed,
            Some(&GitIgnoredEvidence::default()),
        )
        .expect_err("self-ignoring .gitignore must fail equivalence");
        assert_eq!(err.code, "worktree_git_mismatch");
        assert_eq!(err.detail_code, "ignore_rules_hid_files");
        assert!(err.offending_paths.contains(&"src/.gitignore".to_string()));
        assert!(err.offending_paths.contains(&"src/secret.rs".to_string()));

        // Reject .git appearing in ignored entries.
        assert_eq!(
            parse_porcelain_v1_z(b"!! .git/\0"),
            Err("git_verification_failed")
        );
    }
}
