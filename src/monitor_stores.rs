//! Read-only known-store registry lookup, bounded asynchronous registration after formal run
//! creation, strict store-root validation, and per-server opaque selection tokens.
//!
//! Storage path: `%USERPROFILE%\.pairtern-live\known_stores.json`
//!
//! Invariants:
//! - Monitor readers NEVER write, create directories, scan drives, or read vendor configs.
//! - Dispatch registration ONLY runs on a detached background thread after explicit
//!   `--store-root` real tasks (`develop`, `bundle`, `worktree`) succeed at `create_run`.
//! - Formal dispatch callers NEVER wait for disk, locks, or background thread completion.
//! - Frontend clients NEVER transmit raw filesystem paths; only opaque server-issued tokens.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::monitor::current_utc_timestamp;
use crate::notification::reject_duplicate_json_keys;
use crate::protocol::Timestamp;
use crate::storage::STORE_DIR_NAME;
use crate::workflow::is_reparse_or_symlink;

pub const KNOWN_STORES_SCHEMA: &str = "pairtern.monitor.known_stores.v1";
pub const KNOWN_STORES_DIR_NAME: &str = ".pairtern-live";
pub const KNOWN_STORES_FILE_NAME: &str = "known_stores.json";
pub const MAX_KNOWN_STORES: usize = 10;
pub const MAX_KNOWN_STORES_BYTES: u64 = 16 * 1024;
pub const MAX_STORE_ROOT_LEN: usize = 1024;

const KNOWN_STORES_LOCK_FILE: &str = "known_stores.lock";
const KNOWN_STORES_TMP_PREFIX: &str = ".known_stores.tmp.";
const LOCK_MAX_ATTEMPTS: usize = 20;
const LOCK_RETRY_SLEEP: Duration = Duration::from_millis(15);

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);
static NONCE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KnownStoreEntry {
    pub path: String,
    pub last_seen_at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KnownStoresDocument {
    schema: String,
    stores: Vec<KnownStoreEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedKnownStores {
    pub entries: Vec<KnownStoreEntry>,
    pub degraded: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KnownStoreOption {
    pub token: String,
    pub label: String,
    pub path_display: String,
    pub last_seen_at: String,
    pub has_store_dir: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorePathError {
    InvalidSyntax,
    UnsafePath,
    NotFound,
    Io,
}

/// Validates clean absolute local store-root syntax without touching the filesystem.
pub fn validate_store_root_syntax(raw: &str) -> Result<PathBuf, StorePathError> {
    if raw.is_empty()
        || raw.len() > MAX_STORE_ROOT_LEN
        || raw != raw.trim()
        || raw.bytes().any(|b| b < 0x20 || b == 0x7F)
        || raw
            .chars()
            .any(|c| matches!(c, '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return Err(StorePathError::InvalidSyntax);
    }

    #[cfg(windows)]
    {
        use std::path::Prefix;
        if raw.starts_with(r"\\") || raw.as_bytes().iter().skip(2).any(|&b| b == b':') {
            return Err(StorePathError::InvalidSyntax);
        }
        for seg in raw.split(['\\', '/']).skip(1) {
            if seg == "." || seg == ".." {
                return Err(StorePathError::InvalidSyntax);
            }
        }
        let path = Path::new(raw);
        let mut comps = path.components();
        match comps.next() {
            Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_)) => {}
            _ => return Err(StorePathError::InvalidSyntax),
        }
        if !matches!(comps.next(), Some(Component::RootDir)) {
            return Err(StorePathError::InvalidSyntax);
        }
        let mut saw_normal = false;
        for comp in comps {
            match comp {
                Component::Normal(seg) => {
                    let s = seg.to_str().ok_or(StorePathError::InvalidSyntax)?;
                    if s.is_empty() || s.ends_with('.') || s.ends_with(' ') {
                        return Err(StorePathError::InvalidSyntax);
                    }
                    saw_normal = true;
                }
                _ => return Err(StorePathError::InvalidSyntax),
            }
        }
        if !saw_normal {
            return Err(StorePathError::InvalidSyntax);
        }
        Ok(path.to_path_buf())
    }

    #[cfg(not(windows))]
    {
        let path = Path::new(raw);
        if !path.is_absolute()
            || path
                .components()
                .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
        {
            return Err(StorePathError::InvalidSyntax);
        }
        let has_normal = path.components().any(|c| matches!(c, Component::Normal(_)));
        if !has_normal {
            return Err(StorePathError::InvalidSyntax);
        }
        Ok(path.to_path_buf())
    }
}

/// Verifies `path` and all existing ancestors are not symlinks/junctions/reparse points.
/// When `require_exists` is true, `path` must exist as a regular directory.
pub fn validate_store_root_on_disk(
    path: &Path,
    require_exists: bool,
) -> Result<(), StorePathError> {
    let raw = path.to_str().ok_or(StorePathError::InvalidSyntax)?;
    let _ = validate_store_root_syntax(raw)?;

    for anc in path.ancestors().skip(1) {
        if anc.as_os_str().is_empty() || anc.parent().is_none() {
            break;
        }
        match fs::symlink_metadata(anc) {
            Ok(meta) => {
                if is_reparse_or_symlink(&meta) || !meta.is_dir() {
                    return Err(StorePathError::UnsafePath);
                }
            }
            Err(err)
                if err.kind() == io::ErrorKind::NotFound
                    || err.kind() == io::ErrorKind::PermissionDenied => {}
            Err(_) => return Err(StorePathError::UnsafePath),
        }
    }

    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_reparse_or_symlink(&meta) || !meta.is_dir() {
                return Err(StorePathError::UnsafePath);
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if require_exists {
                Err(StorePathError::NotFound)
            } else {
                Ok(())
            }
        }
        Err(_) => Err(StorePathError::UnsafePath),
    }
}

/// Normalizes a validated existing directory path cleanly (strips Windows `\\?\` prefix).
pub fn canonicalize_safe_store_root(path: &Path) -> Result<PathBuf, StorePathError> {
    validate_store_root_on_disk(path, true)?;
    let canon = fs::canonicalize(path).map_err(|_| StorePathError::UnsafePath)?;
    let stripped = strip_verbatim_prefix(canon)?;
    validate_store_root_on_disk(&stripped, true)?;
    Ok(stripped)
}

fn strip_verbatim_prefix(path: PathBuf) -> Result<PathBuf, StorePathError> {
    #[cfg(windows)]
    {
        let s = path.to_str().ok_or(StorePathError::UnsafePath)?;
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            let bytes = rest.as_bytes();
            if bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && bytes[2] == b'\\'
            {
                return Ok(PathBuf::from(rest));
            }
            return Err(StorePathError::UnsafePath);
        }
        if s.starts_with(r"\\") {
            return Err(StorePathError::UnsafePath);
        }
        Ok(path)
    }
    #[cfg(not(windows))]
    {
        Ok(path)
    }
}

/// Canonical deduplication key for comparing store roots (case-insensitive on Windows).
pub fn normalized_store_key(path: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => {
                let s = p.as_os_str().to_str()?;
                parts.push(s.to_ascii_lowercase());
            }
            Component::RootDir => parts.push("/".to_string()),
            Component::Normal(seg) => {
                let s = seg.to_str()?;
                #[cfg(windows)]
                parts.push(s.to_ascii_lowercase());
                #[cfg(not(windows))]
                parts.push(s.to_string());
            }
            Component::CurDir | Component::ParentDir => return None,
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// Returns true iff `<root>/.pairtern` exists as a safe non-reparse directory.
/// Strictly read-only: never creates files or directories.
pub fn store_dir_exists_readonly(root: &Path) -> bool {
    if validate_store_root_on_disk(root, true).is_err() {
        return false;
    }
    let store_dir = root.join(STORE_DIR_NAME);
    matches!(
        fs::symlink_metadata(&store_dir),
        Ok(meta) if !is_reparse_or_symlink(&meta) && meta.is_dir()
    )
}

/// Returns the user profile home directory from `USERPROFILE` (or `HOME` on non-Windows).
pub fn resolve_user_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let raw = std::env::var_os("USERPROFILE")?;
    #[cfg(not(windows))]
    let raw = std::env::var_os("HOME")?;
    let path = PathBuf::from(raw);
    if path.as_os_str().is_empty() {
        return None;
    }
    Some(path)
}

pub fn known_stores_dir(home_dir: &Path) -> PathBuf {
    home_dir.join(KNOWN_STORES_DIR_NAME)
}

pub fn known_stores_path(home_dir: &Path) -> PathBuf {
    known_stores_dir(home_dir).join(KNOWN_STORES_FILE_NAME)
}

fn validate_safe_home_dir(home_dir: &Path) -> Result<PathBuf, &'static str> {
    let raw = home_dir.to_str().ok_or("unsafe_home")?;
    validate_store_root_syntax(raw).map_err(|_| "unsafe_home")?;
    validate_store_root_on_disk(home_dir, true).map_err(|_| "unsafe_home")?;
    Ok(home_dir.to_path_buf())
}

fn verify_existing_live_dir_readonly(home_dir: &Path) -> Result<Option<PathBuf>, &'static str> {
    validate_safe_home_dir(home_dir)?;
    let live_dir = known_stores_dir(home_dir);
    match fs::symlink_metadata(&live_dir) {
        Ok(meta) => {
            if is_reparse_or_symlink(&meta) || !meta.is_dir() {
                return Err("unsafe_live_dir");
            }
            Ok(Some(live_dir))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("io_error"),
    }
}

fn ensure_safe_live_dir(home_dir: &Path) -> Result<PathBuf, &'static str> {
    validate_safe_home_dir(home_dir)?;
    let live_dir = known_stores_dir(home_dir);
    match fs::symlink_metadata(&live_dir) {
        Ok(meta) => {
            if is_reparse_or_symlink(&meta) || !meta.is_dir() {
                return Err("unsafe_live_dir");
            }
            Ok(live_dir)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            match fs::create_dir(&live_dir) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(_) => return Err("create_dir_failed"),
            }
            let meta = fs::symlink_metadata(&live_dir).map_err(|_| "unsafe_live_dir")?;
            if is_reparse_or_symlink(&meta) || !meta.is_dir() {
                return Err("unsafe_live_dir");
            }
            Ok(live_dir)
        }
        Err(_) => Err("unsafe_live_dir"),
    }
}

/// Strictly read-only load of `%USERPROFILE%\.pairtern-live\known_stores.json`.
/// Never creates directories or files, never repairs corrupt files, and degrades safely.
pub fn read_known_stores_readonly(home_dir: &Path) -> LoadedKnownStores {
    let live_dir = match verify_existing_live_dir_readonly(home_dir) {
        Ok(Some(dir)) => dir,
        Ok(None) => {
            return LoadedKnownStores {
                entries: Vec::new(),
                degraded: false,
            };
        }
        Err(_) => {
            return LoadedKnownStores {
                entries: Vec::new(),
                degraded: true,
            };
        }
    };

    read_known_stores_in_live_dir(&live_dir)
}

fn read_known_stores_in_live_dir(live_dir: &Path) -> LoadedKnownStores {
    let file_path = live_dir.join(KNOWN_STORES_FILE_NAME);
    let meta = match fs::symlink_metadata(&file_path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return LoadedKnownStores {
                entries: Vec::new(),
                degraded: false,
            };
        }
        Err(_) => {
            return LoadedKnownStores {
                entries: Vec::new(),
                degraded: true,
            };
        }
    };

    if is_reparse_or_symlink(&meta) || !meta.is_file() || meta.len() > MAX_KNOWN_STORES_BYTES {
        return LoadedKnownStores {
            entries: Vec::new(),
            degraded: true,
        };
    }

    let Ok(file) = File::open(&file_path) else {
        return LoadedKnownStores {
            entries: Vec::new(),
            degraded: true,
        };
    };
    let Ok(handle_meta) = file.metadata() else {
        return LoadedKnownStores {
            entries: Vec::new(),
            degraded: true,
        };
    };
    if is_reparse_or_symlink(&handle_meta) || !handle_meta.is_file() {
        return LoadedKnownStores {
            entries: Vec::new(),
            degraded: true,
        };
    }

    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    if file
        .take(MAX_KNOWN_STORES_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > MAX_KNOWN_STORES_BYTES
    {
        return LoadedKnownStores {
            entries: Vec::new(),
            degraded: true,
        };
    }

    let Ok(text) = String::from_utf8(bytes) else {
        return LoadedKnownStores {
            entries: Vec::new(),
            degraded: true,
        };
    };
    if reject_duplicate_json_keys(&text).is_err() {
        return LoadedKnownStores {
            entries: Vec::new(),
            degraded: true,
        };
    }
    let Ok(doc) = serde_json::from_str::<KnownStoresDocument>(&text) else {
        return LoadedKnownStores {
            entries: Vec::new(),
            degraded: true,
        };
    };
    if doc.schema != KNOWN_STORES_SCHEMA {
        return LoadedKnownStores {
            entries: Vec::new(),
            degraded: true,
        };
    }

    let mut degraded = doc.stores.len() > MAX_KNOWN_STORES;
    let mut seen = BTreeSet::new();
    let mut valid_entries = Vec::new();
    for entry in doc.stores {
        if valid_entries.len() >= MAX_KNOWN_STORES {
            break;
        }
        let Ok(parsed_path) = validate_store_root_syntax(&entry.path) else {
            degraded = true;
            continue;
        };
        if validate_store_root_on_disk(&parsed_path, true).is_err() {
            degraded = true;
            continue;
        }
        let Ok(canon) = canonicalize_safe_store_root(&parsed_path) else {
            degraded = true;
            continue;
        };
        let Some(key) = normalized_store_key(&canon) else {
            degraded = true;
            continue;
        };
        if !seen.insert(key) {
            degraded = true;
            continue;
        }
        let Some(canon_str) = canon.to_str() else {
            degraded = true;
            continue;
        };
        valid_entries.push(KnownStoreEntry {
            path: canon_str.to_string(),
            last_seen_at: entry.last_seen_at,
        });
    }

    LoadedKnownStores {
        entries: valid_entries,
        degraded,
    }
}

struct KnownStoresLockGuard {
    #[cfg(windows)]
    _file: File,
    #[cfg(not(windows))]
    path: PathBuf,
}

impl KnownStoresLockGuard {
    fn try_acquire_bounded(live_dir: &Path) -> Result<Self, &'static str> {
        let lock_path = live_dir.join(KNOWN_STORES_LOCK_FILE);
        if let Ok(meta) = fs::symlink_metadata(&lock_path)
            && (is_reparse_or_symlink(&meta) || !meta.is_file())
        {
            return Err("unsafe_lock_file");
        }

        for attempt in 0..LOCK_MAX_ATTEMPTS {
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                match OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .share_mode(0)
                    .open(&lock_path)
                {
                    Ok(file) => {
                        if let Ok(m) = file.metadata()
                            && !is_reparse_or_symlink(&m)
                            && m.is_file()
                        {
                            return Ok(Self { _file: file });
                        }
                        return Err("unsafe_lock_file");
                    }
                    Err(_) if attempt + 1 < LOCK_MAX_ATTEMPTS => {
                        thread::sleep(LOCK_RETRY_SLEEP);
                    }
                    Err(_) => return Err("lock_contended"),
                }
            }
            #[cfg(not(windows))]
            {
                match OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&lock_path)
                {
                    Ok(_) => return Ok(Self { path: lock_path }),
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                        if attempt + 1 < LOCK_MAX_ATTEMPTS {
                            thread::sleep(LOCK_RETRY_SLEEP);
                        } else {
                            return Err("lock_contended");
                        }
                    }
                    Err(_) => return Err("lock_failed"),
                }
            }
        }
        Err("lock_contended")
    }
}

#[cfg(not(windows))]
impl Drop for KnownStoresLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Synchronously registers an explicit validated store root in
/// `<home_dir>\.pairtern-live\known_stores.json` using bounded lock retries,
/// case-insensitive deduplication, max-10 cap, size budget, and atomic same-directory rename.
///
/// Intended to be invoked ONLY from a detached background thread (or unit tests).
pub fn register_known_store_sync(home_dir: &Path, store_root: &Path) -> Result<(), &'static str> {
    let canon_root = canonicalize_safe_store_root(store_root).map_err(|_| "invalid_store_root")?;
    let canon_str = canon_root.to_str().ok_or("invalid_store_root")?.to_string();
    let new_key = normalized_store_key(&canon_root).ok_or("invalid_store_root")?;

    let live_dir = ensure_safe_live_dir(home_dir)?;
    let _lock = KnownStoresLockGuard::try_acquire_bounded(&live_dir)?;

    let target = live_dir.join(KNOWN_STORES_FILE_NAME);
    if let Ok(meta) = fs::symlink_metadata(&target)
        && (is_reparse_or_symlink(&meta) || !meta.is_file())
    {
        return Err("unsafe_target_file");
    }

    let existing = read_known_stores_in_live_dir(&live_dir);
    let now = current_utc_timestamp();

    let mut merged = Vec::with_capacity(MAX_KNOWN_STORES);
    merged.push(KnownStoreEntry {
        path: canon_str,
        last_seen_at: now,
    });
    for entry in existing.entries {
        if merged.len() >= MAX_KNOWN_STORES {
            break;
        }
        let Some(key) = normalized_store_key(Path::new(&entry.path)) else {
            continue;
        };
        if key == new_key {
            continue;
        }
        merged.push(entry);
    }

    let doc = KnownStoresDocument {
        schema: KNOWN_STORES_SCHEMA.to_string(),
        stores: merged,
    };
    let mut bytes = serde_json::to_vec_pretty(&doc).map_err(|_| "serialize_failed")?;
    bytes.push(b'\n');
    if bytes.len() as u64 > MAX_KNOWN_STORES_BYTES {
        return Err("document_too_large");
    }

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_path = live_dir.join(format!("{KNOWN_STORES_TMP_PREFIX}{pid}.{seq}"));
    let mut tmp_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .map_err(|_| "tmp_create_failed")?;
    let write_res = tmp_file.write_all(&bytes).and_then(|()| tmp_file.flush());
    drop(tmp_file);
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
        return Err("tmp_write_failed");
    }

    match fs::rename(&tmp_path, &target) {
        Ok(()) => Ok(()),
        Err(_) => {
            let _ = fs::remove_file(&tmp_path);
            Err("rename_failed")
        }
    }
}

/// Spawns a fire-and-forget detached background thread to register an explicit store root.
/// Formal dispatch callers return immediately without waiting on disk, locks, or thread exit.
pub fn spawn_register_known_store(home_dir: PathBuf, store_root: PathBuf) {
    let _ = thread::Builder::new()
        .name("pairtern-known-store".to_string())
        .spawn(move || {
            let _ = register_known_store_sync(&home_dir, &store_root);
        });
}

/// Convenience helper for dispatch entrypoints: reads `USERPROFILE` and spawns detached
/// registration if available. Never blocks, never returns an error to the formal caller.
pub fn spawn_register_known_store_for_current_user(store_root: &Path) {
    let Some(home_dir) = resolve_user_home_dir() else {
        return;
    };
    spawn_register_known_store(home_dir, store_root.to_path_buf());
}

/// Spawns detached registration with an injected pre-I/O hook (for deterministic offline
/// fault-injection, barrier, and non-blocking tests).
pub fn spawn_register_known_store_with_hook<F>(home_dir: PathBuf, store_root: PathBuf, hook: F)
where
    F: FnOnce() + Send + 'static,
{
    let _ = thread::Builder::new()
        .name("pairtern-known-store-hook".to_string())
        .spawn(move || {
            hook();
            let _ = register_known_store_sync(&home_dir, &store_root);
        });
}

/// Per-server opaque token directory mapping session-scoped opaque tokens to verified store roots.
/// Prevents clients from requesting arbitrary filesystem paths via query strings.
#[derive(Debug)]
pub struct OpaqueStoreDirectory {
    nonce: [u8; 32],
    token_to_path: BTreeMap<String, PathBuf>,
}

impl Default for OpaqueStoreDirectory {
    fn default() -> Self {
        Self::new()
    }
}

impl OpaqueStoreDirectory {
    pub fn new() -> Self {
        let seq = NONCE_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0u128, |d| d.as_nanos());
        let mono = Instant::now().elapsed().as_nanos();
        let mut hasher = Sha256::new();
        hasher.update(b"pairtern.monitor.store_token_nonce.v1\0");
        hasher.update(pid.to_le_bytes());
        hasher.update(seq.to_le_bytes());
        hasher.update(nanos.to_le_bytes());
        hasher.update(mono.to_le_bytes());
        let nonce: [u8; 32] = hasher.finalize().into();
        Self {
            nonce,
            token_to_path: BTreeMap::new(),
        }
    }

    /// Computes a deterministic per-server opaque token (`st_<16 hex>`) for a canonical path
    /// and registers it in the server's verified lookup map.
    pub fn register_path(&mut self, canonical_path: &Path) -> Option<String> {
        let key = normalized_store_key(canonical_path)?;
        let mut hasher = Sha256::new();
        hasher.update(self.nonce);
        hasher.update(b"\0");
        hasher.update(key.as_bytes());
        let digest = hasher.finalize();
        use std::fmt::Write as _;
        let mut hex = String::with_capacity(19);
        hex.push_str("st_");
        for b in &digest[..8] {
            let _ = write!(hex, "{b:02x}");
        }
        self.token_to_path
            .insert(hex.clone(), canonical_path.to_path_buf());
        Some(hex)
    }

    /// Resolves a client-supplied opaque token strictly from the verified map.
    pub fn resolve_token(&self, token: &str) -> Option<&PathBuf> {
        if !is_valid_opaque_token(token) {
            return None;
        }
        self.token_to_path.get(token)
    }

    /// Refreshes the verified known-stores list read-only from `home_dir`, constraining the
    /// active token map to the currently validated set, and returns client-safe
    /// `KnownStoreOption` items with server-bound opaque tokens.
    pub fn refresh_from_home(&mut self, home_dir: Option<&Path>) -> (Vec<KnownStoreOption>, bool) {
        self.token_to_path.clear();
        let Some(home) = home_dir else {
            return (Vec::new(), false);
        };
        let loaded = read_known_stores_readonly(home);
        let mut options = Vec::with_capacity(loaded.entries.len());
        for entry in loaded.entries {
            let path = PathBuf::from(&entry.path);
            let Some(token) = self.register_path(&path) else {
                continue;
            };
            let label = safe_store_label(&path);
            let has_store_dir = store_dir_exists_readonly(&path);
            options.push(KnownStoreOption {
                token,
                label,
                path_display: sanitize_path_display(&entry.path),
                last_seen_at: entry.last_seen_at.as_str().to_string(),
                has_store_dir,
            });
        }
        (options, loaded.degraded)
    }

    /// Returns the normalized keys of all store roots currently authorized in this directory.
    pub fn active_normalized_keys(&self) -> BTreeSet<String> {
        self.token_to_path
            .values()
            .filter_map(|p| normalized_store_key(p))
            .collect()
    }
}

pub fn is_valid_opaque_token(token: &str) -> bool {
    if let Some(rest) = token.strip_prefix("st_") {
        rest.len() == 16
            && rest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    } else {
        false
    }
}

pub fn safe_store_label(path: &Path) -> String {
    let raw = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("store");
    sanitize_path_display(raw)
}

pub fn sanitize_path_display(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_control()
                || matches!(
                    c,
                    '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}'
                )
            {
                ' '
            } else {
                c
            }
        })
        .collect()
}
