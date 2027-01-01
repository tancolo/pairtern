//! Built-in strictly read-only IPv4 loopback HTTP server for PairTern Local Web Monitor.
//!
//! Security & Operational Invariants:
//! - Binds ONLY `127.0.0.1:0` (IPv4 loopback ephemeral port) via `std::net::TcpListener`.
//! - Serves ONLY `GET /`, `GET /api/snapshot` (plus `?store=<opaque_token>` / `?keepalive=1`),
//!   and `GET /api/detail?store=<opaque_token>&run=<run_id>&kind=<task|delivery|files|review>`.
//! - Calls ONLY strictly read-only monitor snapshot and detail queries; zero writes, zero AI/exec calls.
//! - Rejects non-GET with `405 Method Not Allowed`, request bodies & header framing conflicts with
//!   `400 Bad Request`, bad/missing/duplicate `Host` (`400`/`403`), cross-origin `Origin` or
//!   `Sec-Fetch-Site` (`403`), unknown routes (`404`), headers > 4096 bytes (`431`), slow reads
//!   past 3s absolute request deadline (`408`), and >8 concurrent connections (`503`).
//! - Zero CORS headers; strict `Cache-Control: no-store`, `X-Content-Type-Options: nosniff`,
//!   `X-Frame-Options: DENY`, and SHA-256 hashed CSP (`default-src 'none'`, `connect-src 'self'`,
//!   `frame-ancestors 'none'`, `base-uri 'none'`).
//! - Shared short-cycle per-root in-memory snapshot cache avoids duplicate scans under concurrency.
//! - Auto-exits after 30s without initial valid connection or 60s after last valid activity;
//!   invalid/rejected requests NEVER extend server lifetime.

use std::collections::{BTreeSet, HashMap};
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::monitor::{
    DEFAULT_MONITOR_SNAPSHOT_LIMIT, MAX_DETAIL_RESPONSE_BYTES, MONITOR_DETAIL_SCHEMA,
    MonitorDetailKind, MonitorRunDetail, MonitorSnapshot, current_utc_timestamp,
    is_safe_display_run_id, query_monitor_run_detail, query_monitor_snapshot,
};
use crate::monitor_launch::{LaunchOutcome, launch_monitor_browser};
use crate::monitor_stores::{
    KnownStoreOption, OpaqueStoreDirectory, canonicalize_safe_store_root, is_valid_opaque_token,
    normalized_store_key, resolve_user_home_dir, safe_store_label, sanitize_path_display,
    store_dir_exists_readonly, validate_store_root_on_disk,
};
use crate::protocol::{ProtocolError, RunId};

pub const MONITOR_HTML: &str = include_str!("../assets/monitor.html");

pub const MAX_REQUEST_HEADER_BYTES: usize = 4096;
pub const MAX_CONCURRENT_CONNECTIONS: usize = 8;
pub const DEFAULT_REQUEST_DEADLINE: Duration = Duration::from_secs(3);
pub const DEFAULT_INITIAL_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
pub const DEFAULT_CACHE_TTL: Duration = Duration::from_millis(1500);

const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(25);
const MAX_CACHED_ROOTS: usize = 16;
const MAX_RESPONSE_WRITE_RESERVE: Duration = Duration::from_millis(250);
const HEADER_READ_SLICE_TIMEOUT: Duration = Duration::from_millis(100);
const GRACEFUL_CLOSE_DRAIN_BUDGET: Duration = Duration::from_millis(25);
const GRACEFUL_CLOSE_MAX_DRAIN_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorCliMode {
    Web { no_open: bool },
    Cli,
}

/// Shared CLI argument parser for `pairtern [--store-root <DIR>] monitor ...`.
/// Both `src/main.rs` and integration tests route through this exact parser.
pub fn parse_monitor_args(args: &[&str]) -> Result<MonitorCliMode, &'static str> {
    match args {
        [] => Ok(MonitorCliMode::Web { no_open: false }),
        ["--no-open"] => Ok(MonitorCliMode::Web { no_open: true }),
        ["--cli"] => Ok(MonitorCliMode::Cli),
        _ => Err("usage_invalid_arguments"),
    }
}

#[derive(Debug, Clone)]
pub struct MonitorServerConfig {
    pub initial_connect_timeout: Duration,
    pub idle_timeout: Duration,
    pub request_deadline: Duration,
    pub cache_ttl: Duration,
    pub max_connections: usize,
}

impl Default for MonitorServerConfig {
    fn default() -> Self {
        Self {
            initial_connect_timeout: DEFAULT_INITIAL_CONNECT_TIMEOUT,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            request_deadline: DEFAULT_REQUEST_DEADLINE,
            cache_ttl: DEFAULT_CACHE_TTL,
            max_connections: MAX_CONCURRENT_CONNECTIONS,
        }
    }
}

#[derive(Debug, Clone)]
pub enum MonitorStoreMode {
    /// Explicitly bound via `--store-root <DIR>`. Never lists or switches to other roots.
    Explicit(PathBuf),
    /// Bare `pairtern monitor`: validates `cwd` first; if `cwd` lacks `.pairtern/`, serves
    /// known-store picker or empty state using read-only `known_stores.json`.
    AutoCwd {
        cwd: PathBuf,
        home_dir: Option<PathBuf>,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct ActiveStoreInfo {
    pub token: String,
    pub label: String,
    pub path_display: String,
}

#[derive(Debug, Serialize)]
struct SnapshotApiResponse<'a> {
    ok: bool,
    server_time: String,
    store_binding_mode: &'static str,
    selection_required: bool,
    active_store: Option<ActiveStoreInfo>,
    known_stores: Vec<KnownStoreOption>,
    known_stores_degraded: bool,
    served_from_cache: bool,
    cache_age_ms: u64,
    snapshot: Option<&'a MonitorSnapshot>,
}

#[derive(Debug, Serialize)]
struct KeepaliveApiResponse {
    ok: bool,
    keepalive: bool,
    server_time: String,
}

#[derive(Debug, Serialize)]
struct DetailApiResponse {
    ok: bool,
    schema: &'static str,
    server_time: String,
    store_binding_mode: &'static str,
    active_store: ActiveStoreInfo,
    run_id: String,
    kind: MonitorDetailKind,
    detail: MonitorRunDetail,
}

/// Normalizes HTML line endings per HTML input-stream preprocessing rules:
/// CRLF (`\r\n`) and standalone CR (`\r`) are both converted to LF (`\n`).
fn normalize_html_newlines(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            out.push('\n');
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
            } else {
                i += 1;
            }
        } else {
            let start = i;
            while i < bytes.len() && bytes[i] != b'\r' {
                i += 1;
            }
            out.push_str(&input[start..i]);
        }
    }
    out
}

/// Extracts the exact single embedded `<script>` or `<style>` inner content from HTML,
/// normalizes CRLF and lone CR line endings to LF (matching browser HTML parsing before
/// CSP hash verification), and returns its standard base64-encoded SHA-256 hash.
pub fn extract_tag_sha256_base64(html: &str, open_tag: &str, close_tag: &str) -> Option<String> {
    let start_idx = html.find(open_tag)? + open_tag.len();
    let rest = &html[start_idx..];
    let end_rel = rest.find(close_tag)?;
    let content = &rest[..end_rel];
    // Ensure there is not a second block of the same tag.
    if rest[end_rel + close_tag.len()..].contains(open_tag) {
        return None;
    }
    let normalized = normalize_html_newlines(content);
    let digest = Sha256::digest(normalized.as_bytes());
    Some(base64_encode(&digest))
}

/// Builds the strict Content-Security-Policy header for `MONITOR_HTML` with exact SHA-256
/// hashes for the single embedded `<script>` and `<style>` blocks (no `'unsafe-inline'`).
pub fn monitor_csp_header() -> String {
    let script_hash = extract_tag_sha256_base64(MONITOR_HTML, "<script>", "</script>")
        .expect("embedded monitor.html must contain exactly one <script> block");
    let style_hash = extract_tag_sha256_base64(MONITOR_HTML, "<style>", "</style>")
        .expect("embedded monitor.html must contain exactly one <style> block");
    format!(
        "default-src 'none'; connect-src 'self'; script-src 'sha256-{script_hash}'; style-src 'sha256-{style_hash}'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'; object-src 'none'"
    )
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let mut i = 0;
    while i < bytes.len() {
        let b0 = bytes[i];
        let b1 = if i + 1 < bytes.len() { bytes[i + 1] } else { 0 };
        let b2 = if i + 2 < bytes.len() { bytes[i + 2] } else { 0 };
        let n = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        if i + 1 < bytes.len() {
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if i + 2 < bytes.len() {
            out.push(TABLE[(n & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        i += 3;
    }
    out
}

struct CachedSnapshot {
    fetched_at: Instant,
    snapshot: Arc<MonitorSnapshot>,
}

struct PerRootSlot {
    entry: Mutex<Option<CachedSnapshot>>,
}

struct SnapshotCache {
    ttl: Duration,
    slots: Mutex<HashMap<String, Arc<PerRootSlot>>>,
    scan_count: AtomicU64,
}

impl SnapshotCache {
    fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            slots: Mutex::new(HashMap::new()),
            scan_count: AtomicU64::new(0),
        }
    }

    fn scan_count(&self) -> u64 {
        self.scan_count.load(Ordering::Acquire)
    }

    fn retain_roots(&self, allowed_keys: &BTreeSet<String>) {
        if let Ok(mut map) = self.slots.lock() {
            map.retain(|k, _| allowed_keys.contains(k));
        }
    }

    fn get_or_refresh(
        &self,
        root: &Path,
    ) -> Result<(Arc<MonitorSnapshot>, bool, u64), &'static str> {
        let key = normalized_store_key(root).ok_or("invalid_store_root")?;
        let slot = {
            let mut map = self.slots.lock().map_err(|_| "cache_poisoned")?;
            if let Some(existing) = map.get(&key) {
                Arc::clone(existing)
            } else {
                if map.len() >= MAX_CACHED_ROOTS
                    && let Some(evict_key) = map.keys().next().cloned()
                {
                    map.remove(&evict_key);
                }
                let created = Arc::new(PerRootSlot {
                    entry: Mutex::new(None),
                });
                map.insert(key, Arc::clone(&created));
                created
            }
        };

        let mut guard = slot.entry.lock().map_err(|_| "cache_poisoned")?;
        if let Some(cached) = guard.as_ref() {
            let age = cached.fetched_at.elapsed();
            if age < self.ttl {
                return Ok((
                    Arc::clone(&cached.snapshot),
                    true,
                    u64::try_from(age.as_millis()).unwrap_or(u64::MAX),
                ));
            }
        }

        let fresh = query_monitor_snapshot(root, DEFAULT_MONITOR_SNAPSHOT_LIMIT)
            .map_err(|_| "snapshot_unavailable")?;
        self.scan_count.fetch_add(1, Ordering::Release);
        let arc = Arc::new(fresh);
        *guard = Some(CachedSnapshot {
            fetched_at: Instant::now(),
            snapshot: Arc::clone(&arc),
        });
        Ok((arc, false, 0))
    }
}

struct ActivityState {
    started_at: Instant,
    has_valid_client: bool,
    last_valid_activity: Option<Instant>,
}

impl ActivityState {
    fn new() -> Self {
        Self {
            started_at: Instant::now(),
            has_valid_client: false,
            last_valid_activity: None,
        }
    }

    fn record_valid_activity(&mut self) {
        self.has_valid_client = true;
        self.last_valid_activity = Some(Instant::now());
    }

    fn should_shutdown(&self, cfg: &MonitorServerConfig) -> bool {
        match (self.has_valid_client, self.last_valid_activity) {
            (true, Some(last)) => last.elapsed() >= cfg.idle_timeout,
            _ => self.started_at.elapsed() >= cfg.initial_connect_timeout,
        }
    }
}

struct StoreResolverState {
    mode: MonitorStoreMode,
    explicit_token: Option<String>,
    cwd_token: Option<String>,
    directory: OpaqueStoreDirectory,
}

impl StoreResolverState {
    fn new(mode: MonitorStoreMode) -> Result<Self, &'static str> {
        let mut directory = OpaqueStoreDirectory::new();
        let (explicit_token, cwd_token) = match &mode {
            MonitorStoreMode::Explicit(root) => {
                validate_store_root_on_disk(root, false).map_err(|_| "invalid_store_root")?;
                let reg_path = canonicalize_safe_store_root(root).unwrap_or_else(|_| root.clone());
                let token = directory
                    .register_path(&reg_path)
                    .ok_or("invalid_store_root")?;
                (Some(token), None)
            }
            MonitorStoreMode::AutoCwd { cwd, .. } => {
                validate_store_root_on_disk(cwd, true).map_err(|_| "invalid_store_root")?;
                let canon_cwd =
                    canonicalize_safe_store_root(cwd).map_err(|_| "invalid_store_root")?;
                let token = if store_dir_exists_readonly(&canon_cwd) {
                    Some(
                        directory
                            .register_path(&canon_cwd)
                            .ok_or("invalid_store_root")?,
                    )
                } else {
                    None
                };
                (None, token)
            }
        };
        Ok(Self {
            mode,
            explicit_token,
            cwd_token,
            directory,
        })
    }

    fn resolve_request(
        &mut self,
        requested_store_token: Option<&str>,
    ) -> (
        Result<ResolvedStoreSelection, HttpError>,
        Option<BTreeSet<String>>,
    ) {
        match &self.mode {
            MonitorStoreMode::Explicit(root) => {
                let Some(bound_token) = self.explicit_token.clone() else {
                    return (Err(HttpError::InternalError), None);
                };
                if let Some(tok) = requested_store_token
                    && tok != bound_token
                {
                    return (Err(HttpError::InvalidStoreSelection), None);
                }
                if validate_store_root_on_disk(root, false).is_err() {
                    return (Err(HttpError::InvalidStoreSelection), None);
                }
                let display_path = root.to_string_lossy().into_owned();
                (
                    Ok(ResolvedStoreSelection {
                        binding_mode: "explicit",
                        selection_required: false,
                        target_root: Some(root.clone()),
                        active_store: Some(ActiveStoreInfo {
                            token: bound_token,
                            label: safe_store_label(root),
                            path_display: sanitize_path_display(&display_path),
                        }),
                        known_stores: Vec::new(),
                        known_stores_degraded: false,
                    }),
                    None,
                )
            }
            MonitorStoreMode::AutoCwd { cwd, home_dir } => {
                let (known_stores, degraded) =
                    self.directory.refresh_from_home(home_dir.as_deref());
                let valid_cwd = if store_dir_exists_readonly(cwd) {
                    canonicalize_safe_store_root(cwd).ok()
                } else {
                    None
                };
                self.cwd_token = valid_cwd
                    .as_ref()
                    .and_then(|canon_cwd| self.directory.register_path(canon_cwd));
                let allowed_keys = Some(self.directory.active_normalized_keys());

                if let Some(tok) = requested_store_token {
                    if !is_valid_opaque_token(tok) {
                        return (Err(HttpError::InvalidStoreSelection), allowed_keys);
                    }
                    let Some(resolved_path) = self.directory.resolve_token(tok).cloned() else {
                        return (Err(HttpError::InvalidStoreSelection), allowed_keys);
                    };
                    if validate_store_root_on_disk(&resolved_path, true).is_err() {
                        return (Err(HttpError::InvalidStoreSelection), allowed_keys);
                    }
                    let binding_mode =
                        if self.cwd_token.as_deref() == Some(tok) && valid_cwd.is_some() {
                            "cwd"
                        } else {
                            "unbound"
                        };
                    let display_path = resolved_path.to_string_lossy().into_owned();
                    return (
                        Ok(ResolvedStoreSelection {
                            binding_mode,
                            selection_required: false,
                            target_root: Some(resolved_path.clone()),
                            active_store: Some(ActiveStoreInfo {
                                token: tok.to_string(),
                                label: safe_store_label(&resolved_path),
                                path_display: sanitize_path_display(&display_path),
                            }),
                            known_stores,
                            known_stores_degraded: degraded,
                        }),
                        allowed_keys,
                    );
                }

                if let Some(canon_cwd) = valid_cwd {
                    let Some(cwd_tok) = self.cwd_token.clone() else {
                        return (Err(HttpError::InternalError), allowed_keys);
                    };
                    let display_path = canon_cwd.to_string_lossy().into_owned();
                    return (
                        Ok(ResolvedStoreSelection {
                            binding_mode: "cwd",
                            selection_required: false,
                            target_root: Some(canon_cwd.clone()),
                            active_store: Some(ActiveStoreInfo {
                                token: cwd_tok,
                                label: safe_store_label(&canon_cwd),
                                path_display: sanitize_path_display(&display_path),
                            }),
                            known_stores,
                            known_stores_degraded: degraded,
                        }),
                        allowed_keys,
                    );
                }

                (
                    Ok(ResolvedStoreSelection {
                        binding_mode: "unbound",
                        selection_required: true,
                        target_root: None,
                        active_store: None,
                        known_stores,
                        known_stores_degraded: degraded,
                    }),
                    allowed_keys,
                )
            }
        }
    }
}

struct ResolvedStoreSelection {
    binding_mode: &'static str,
    selection_required: bool,
    target_root: Option<PathBuf>,
    active_store: Option<ActiveStoreInfo>,
    known_stores: Vec<KnownStoreOption>,
    known_stores_degraded: bool,
}

struct ServerShared {
    port: u16,
    expected_host: String,
    expected_origin: String,
    csp_header: String,
    config: MonitorServerConfig,
    shutdown: Arc<AtomicBool>,
    active_conns: Arc<AtomicUsize>,
    activity: Mutex<ActivityState>,
    resolver: Mutex<StoreResolverState>,
    cache: SnapshotCache,
}

pub struct MonitorWebServer {
    listener: TcpListener,
    addr: SocketAddr,
    url: String,
    shared: Arc<ServerShared>,
}

pub struct MonitorServerHandle {
    addr: SocketAddr,
    url: String,
    shared: Arc<ServerShared>,
    thread: Option<JoinHandle<()>>,
}

impl MonitorServerHandle {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn scan_count(&self) -> u64 {
        self.shared.cache.scan_count()
    }

    pub fn shutdown(&self) {
        self.shared.shutdown.store(true, Ordering::SeqCst);
    }

    pub fn join(mut self) {
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for MonitorServerHandle {
    fn drop(&mut self) {
        self.shared.shutdown.store(true, Ordering::SeqCst);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl MonitorWebServer {
    pub fn bind(
        store_mode: MonitorStoreMode,
        config: MonitorServerConfig,
    ) -> Result<Self, &'static str> {
        let resolver = StoreResolverState::new(store_mode)?;
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|_| "bind_failed")?;
        listener
            .set_nonblocking(true)
            .map_err(|_| "nonblocking_failed")?;
        let addr = listener.local_addr().map_err(|_| "local_addr_failed")?;
        let port = addr.port();
        let url = format!("http://127.0.0.1:{port}/");
        let shared = Arc::new(ServerShared {
            port,
            expected_host: format!("127.0.0.1:{port}"),
            expected_origin: format!("http://127.0.0.1:{port}"),
            csp_header: monitor_csp_header(),
            cache: SnapshotCache::new(config.cache_ttl),
            config,
            shutdown: Arc::new(AtomicBool::new(false)),
            active_conns: Arc::new(AtomicUsize::new(0)),
            activity: Mutex::new(ActivityState::new()),
            resolver: Mutex::new(resolver),
        });
        Ok(Self {
            listener,
            addr,
            url,
            shared,
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn port(&self) -> u16 {
        self.shared.port
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn shutdown_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shared.shutdown)
    }

    pub fn scan_count(&self) -> u64 {
        self.shared.cache.scan_count()
    }

    pub fn spawn(self) -> Result<MonitorServerHandle, &'static str> {
        let addr = self.addr;
        let url = self.url.clone();
        let shared = Arc::clone(&self.shared);
        let thread = thread::Builder::new()
            .name("pairtern-monitor-web".to_string())
            .spawn(move || {
                self.run();
            })
            .map_err(|_| "spawn_server_failed")?;
        Ok(MonitorServerHandle {
            addr,
            url,
            shared,
            thread: Some(thread),
        })
    }

    pub fn run(self) {
        let shared = self.shared;
        let listener = self.listener;

        loop {
            if shared.shutdown.load(Ordering::Acquire) {
                break;
            }
            if let Ok(activity) = shared.activity.lock()
                && activity.should_shutdown(&shared.config)
            {
                shared.shutdown.store(true, Ordering::SeqCst);
                break;
            }

            match listener.accept() {
                Ok((stream, _peer)) => {
                    if !try_acquire_conn_slot(&shared.active_conns, shared.config.max_connections) {
                        reject_overloaded_stream(stream, &shared.csp_header);
                        continue;
                    }
                    let shared_clone = Arc::clone(&shared);
                    let spawn_res = thread::Builder::new()
                        .name("pairtern-mon-req".to_string())
                        .spawn(move || {
                            let _guard = ConnSlotGuard(Arc::clone(&shared_clone.active_conns));
                            handle_connection(stream, &shared_clone);
                        });
                    if spawn_res.is_err() {
                        shared.active_conns.fetch_sub(1, Ordering::AcqRel);
                    }
                }
                Err(_) => {
                    thread::sleep(ACCEPT_POLL_INTERVAL);
                }
            }
        }

        drop(listener);
    }
}

fn try_acquire_conn_slot(counter: &AtomicUsize, max: usize) -> bool {
    let mut cur = counter.load(Ordering::Acquire);
    loop {
        if cur >= max {
            return false;
        }
        match counter.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(observed) => cur = observed,
        }
    }
}

struct ConnSlotGuard(Arc<AtomicUsize>);

impl Drop for ConnSlotGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn reject_overloaded_stream(mut stream: TcpStream, csp_header: &str) {
    let deadline = Instant::now() + Duration::from_millis(60);
    let _ = stream.set_nonblocking(false);
    let resp = build_http_response(
        503,
        "Service Unavailable",
        "application/json; charset=utf-8",
        csp_header,
        None,
        b"{\"error\":\"too_many_connections\"}\n",
    );
    write_response_bounded(&mut stream, &resp, deadline);
    // Bounded RFC 7230 §6.6 drain so Windows Winsock delivers the full 503 response
    // cleanly without emitting TCP RST when unread request bytes remain buffered.
    let drain_deadline = (Instant::now() + GRACEFUL_CLOSE_DRAIN_BUDGET).min(deadline);
    let mut drain = [0u8; 512];
    let mut drained = 0usize;
    while drained < GRACEFUL_CLOSE_MAX_DRAIN_BYTES {
        let remaining = drain_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let _ = stream.set_read_timeout(Some(remaining));
        match stream.read(&mut drain) {
            Ok(0) => break,
            Ok(n) => drained = drained.saturating_add(n),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HttpError {
    BadRequest,
    Forbidden,
    InvalidStoreSelection,
    NotFound,
    MethodNotAllowed,
    RequestTimeout,
    HeaderTooLarge,
    InternalError,
}

impl HttpError {
    fn into_response(self, csp_header: &str) -> Vec<u8> {
        match self {
            Self::BadRequest => build_http_response(
                400,
                "Bad Request",
                "application/json; charset=utf-8",
                csp_header,
                None,
                b"{\"error\":\"bad_request\"}\n",
            ),
            Self::Forbidden => build_http_response(
                403,
                "Forbidden",
                "application/json; charset=utf-8",
                csp_header,
                None,
                b"{\"error\":\"forbidden\"}\n",
            ),
            Self::InvalidStoreSelection => build_http_response(
                403,
                "Forbidden",
                "application/json; charset=utf-8",
                csp_header,
                None,
                b"{\"error\":\"store_selection_invalid\"}\n",
            ),
            Self::NotFound => build_http_response(
                404,
                "Not Found",
                "application/json; charset=utf-8",
                csp_header,
                None,
                b"{\"error\":\"not_found\"}\n",
            ),
            Self::MethodNotAllowed => build_http_response(
                405,
                "Method Not Allowed",
                "application/json; charset=utf-8",
                csp_header,
                Some("Allow: GET\r\n"),
                b"{\"error\":\"method_not_allowed\"}\n",
            ),
            Self::RequestTimeout => build_http_response(
                408,
                "Request Timeout",
                "application/json; charset=utf-8",
                csp_header,
                None,
                b"{\"error\":\"request_timeout\"}\n",
            ),
            Self::HeaderTooLarge => build_http_response(
                431,
                "Request Header Fields Too Large",
                "application/json; charset=utf-8",
                csp_header,
                None,
                b"{\"error\":\"header_too_large\"}\n",
            ),
            Self::InternalError => build_http_response(
                500,
                "Internal Server Error",
                "application/json; charset=utf-8",
                csp_header,
                None,
                b"{\"error\":\"internal_error\"}\n",
            ),
        }
    }
}

fn build_http_response(
    status_code: u16,
    reason: &str,
    content_type: &str,
    csp_header: &str,
    extra_header_line: Option<&str>,
    body: &[u8],
) -> Vec<u8> {
    let mut header = format!(
        "HTTP/1.1 {status_code} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         Cache-Control: no-store\r\n\
         Pragma: no-cache\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Referrer-Policy: no-referrer\r\n\
         Content-Security-Policy: {csp_header}\r\n",
        body.len()
    );
    if let Some(extra) = extra_header_line {
        header.push_str(extra);
    }
    header.push_str("\r\n");

    let mut out = Vec::with_capacity(header.len() + body.len());
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(body);
    out
}

enum Route {
    IndexHtml,
    ApiSnapshot {
        store_token: Option<String>,
        keepalive: bool,
    },
    ApiDetail {
        store_token: String,
        run_id: RunId,
        kind: MonitorDetailKind,
    },
}

fn compute_header_read_deadline(
    started_at: Instant,
    request_deadline: Duration,
) -> (Instant, Instant) {
    let total_deadline = started_at + request_deadline;
    let write_reserve = (request_deadline / 4).min(MAX_RESPONSE_WRITE_RESERVE);
    let read_budget = request_deadline.saturating_sub(write_reserve);
    (started_at + read_budget, total_deadline)
}

fn handle_connection(mut stream: TcpStream, shared: &ServerShared) {
    let started_at = Instant::now();
    let (header_read_deadline, total_deadline) =
        compute_header_read_deadline(started_at, shared.config.request_deadline);
    let _ = stream.set_nonblocking(false);

    let result = match read_request_headers(&mut stream, header_read_deadline) {
        Ok((header_bytes, trailing_bytes)) => {
            parse_and_validate_request(&header_bytes, trailing_bytes, &mut stream, shared)
                .and_then(|route| dispatch_route(route, shared))
        }
        Err(err) => Err(err),
    };

    let response_bytes = match result {
        Ok(bytes) => {
            if let Ok(mut act) = shared.activity.lock() {
                act.record_valid_activity();
            }
            bytes
        }
        Err(err) => err.into_response(&shared.csp_header),
    };

    write_response_bounded(&mut stream, &response_bytes, total_deadline);
}

fn read_request_headers(
    stream: &mut TcpStream,
    deadline: Instant,
) -> Result<(Vec<u8>, usize), HttpError> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 512];

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(HttpError::RequestTimeout);
        }
        let slice_timeout = remaining.min(HEADER_READ_SLICE_TIMEOUT);
        let _ = stream.set_read_timeout(Some(slice_timeout));

        match stream.read(&mut chunk) {
            Ok(0) => return Err(HttpError::BadRequest),
            Ok(n) => {
                let prev_len = buf.len();
                buf.extend_from_slice(&chunk[..n]);

                let search_start = prev_len.saturating_sub(3);
                if let Some(rel_pos) = find_header_end(&buf[search_start..]) {
                    let header_end = search_start + rel_pos + 4;
                    if header_end > MAX_REQUEST_HEADER_BYTES {
                        return Err(HttpError::HeaderTooLarge);
                    }
                    let trailing = buf.len().saturating_sub(header_end);
                    buf.truncate(header_end);
                    return Ok((buf, trailing));
                }

                if buf.len() > MAX_REQUEST_HEADER_BYTES {
                    return Err(HttpError::HeaderTooLarge);
                }
            }
            Err(err)
                if err.kind() == io::ErrorKind::WouldBlock
                    || err.kind() == io::ErrorKind::TimedOut =>
            {
                if Instant::now() >= deadline {
                    return Err(HttpError::RequestTimeout);
                }
                continue;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(HttpError::BadRequest),
        }
    }
}

fn find_header_end(slice: &[u8]) -> Option<usize> {
    slice.windows(4).position(|w| w == b"\r\n\r\n")
}

fn write_response_bounded(stream: &mut TcpStream, data: &[u8], deadline: Instant) {
    let mut offset = 0;
    while offset < data.len() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let _ = stream.set_write_timeout(Some(remaining.min(Duration::from_millis(500))));
        match stream.write(&data[offset..]) {
            Ok(0) => break,
            Ok(n) => offset += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Write);

    // Drain any already-buffered unread request bytes non-blockingly so Windows does not
    // send TCP RST on close (e.g., after 431 Header Too Large) without delaying slot release.
    if stream.set_nonblocking(true).is_ok() {
        let mut drain = [0u8; 512];
        let mut drained = 0usize;
        while drained < GRACEFUL_CLOSE_MAX_DRAIN_BYTES {
            match stream.read(&mut drain) {
                Ok(0) => break,
                Ok(n) => drained = drained.saturating_add(n),
                Err(_) => break,
            }
        }
        let _ = stream.set_nonblocking(false);
    }
}

fn parse_and_validate_request(
    header_bytes: &[u8],
    trailing_bytes: usize,
    stream: &mut TcpStream,
    shared: &ServerShared,
) -> Result<Route, HttpError> {
    if header_bytes.len() > MAX_REQUEST_HEADER_BYTES || header_bytes.contains(&0) {
        return Err(HttpError::BadRequest);
    }
    let text = std::str::from_utf8(header_bytes).map_err(|_| HttpError::BadRequest)?;
    let header_block = text.strip_suffix("\r\n\r\n").ok_or(HttpError::BadRequest)?;

    // Reject any bare CR or bare LF inside the header block.
    let mut lines = header_block.split("\r\n");
    let request_line = lines.next().ok_or(HttpError::BadRequest)?;
    if request_line.contains('\r') || request_line.contains('\n') {
        return Err(HttpError::BadRequest);
    }

    let mut req_parts = request_line.split(' ');
    let method = req_parts.next().ok_or(HttpError::BadRequest)?;
    let target = req_parts.next().ok_or(HttpError::BadRequest)?;
    let version = req_parts.next().ok_or(HttpError::BadRequest)?;
    if req_parts.next().is_some()
        || method.is_empty()
        || !method.bytes().all(|b| b.is_ascii_uppercase())
        || target.is_empty()
        || !matches!(version, "HTTP/1.1" | "HTTP/1.0")
    {
        return Err(HttpError::BadRequest);
    }

    let mut host: Option<&str> = None;
    let mut origin: Option<&str> = None;
    let mut sec_fetch_site: Option<&str> = None;
    let mut content_length: Option<&str> = None;
    let mut saw_transfer_encoding = false;

    for line in lines {
        if line.is_empty()
            || line.contains('\r')
            || line.contains('\n')
            || line.starts_with(' ')
            || line.starts_with('\t')
        {
            return Err(HttpError::BadRequest);
        }
        let Some((raw_name, raw_value)) = line.split_once(':') else {
            return Err(HttpError::BadRequest);
        };
        if raw_name.is_empty() || !raw_name.bytes().all(is_http_token_byte) {
            return Err(HttpError::BadRequest);
        }
        if raw_value
            .bytes()
            .any(|b| (b < 0x20 && b != b'\t') || b == 0x7F)
        {
            return Err(HttpError::BadRequest);
        }
        let val = raw_value.trim_matches([' ', '\t']);

        if raw_name.eq_ignore_ascii_case("host") {
            if host.is_some() || val.is_empty() {
                return Err(HttpError::BadRequest);
            }
            host = Some(val);
        } else if raw_name.eq_ignore_ascii_case("origin") {
            if origin.is_some() {
                return Err(HttpError::BadRequest);
            }
            origin = Some(val);
        } else if raw_name.eq_ignore_ascii_case("sec-fetch-site") {
            if sec_fetch_site.is_some() {
                return Err(HttpError::BadRequest);
            }
            sec_fetch_site = Some(val);
        } else if raw_name.eq_ignore_ascii_case("content-length") {
            if content_length.is_some()
                || val.is_empty()
                || !val.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(HttpError::BadRequest);
            }
            content_length = Some(val);
        } else if raw_name.eq_ignore_ascii_case("transfer-encoding") {
            if saw_transfer_encoding {
                return Err(HttpError::BadRequest);
            }
            saw_transfer_encoding = true;
        }
    }

    // Reject Transfer-Encoding and CL/TE smuggling conflicts strictly.
    if saw_transfer_encoding {
        return Err(HttpError::BadRequest);
    }

    // Host header is mandatory and must match exact 127.0.0.1:<port>.
    let Some(host_val) = host else {
        return Err(HttpError::BadRequest);
    };
    if host_val != shared.expected_host {
        return Err(HttpError::Forbidden);
    }

    // Origin (if present) must match exact same-origin http://127.0.0.1:<port>.
    if let Some(origin_val) = origin
        && origin_val != shared.expected_origin
    {
        return Err(HttpError::Forbidden);
    }

    // Sec-Fetch-Site (if present) must be same-origin or none.
    if let Some(sfs_val) = sec_fetch_site
        && !matches!(sfs_val, "same-origin" | "none")
    {
        return Err(HttpError::Forbidden);
    }

    // Only GET is allowed; all other HTTP methods return 405 Method Not Allowed.
    if method != "GET" {
        return Err(HttpError::MethodNotAllowed);
    }

    // Reject any request body on GET (Content-Length or trailing/smuggled bytes).
    if content_length.is_some() || trailing_bytes > 0 || has_unexpected_buffered_bytes(stream) {
        return Err(HttpError::BadRequest);
    }

    parse_route(target)
}

fn has_unexpected_buffered_bytes(stream: &mut TcpStream) -> bool {
    if stream.set_nonblocking(true).is_err() {
        return false;
    }
    let mut probe = [0u8; 1];
    let has_bytes = matches!(stream.peek(&mut probe), Ok(n) if n > 0);
    let _ = stream.set_nonblocking(false);
    has_bytes
}

fn is_http_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn parse_route(target: &str) -> Result<Route, HttpError> {
    if !target.starts_with('/')
        || target.contains('\\')
        || target.contains('#')
        || target.contains('%')
        || target.contains("//")
        || target
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7F || !b.is_ascii())
    {
        return Err(HttpError::BadRequest);
    }

    let (path, query_opt) = match target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (target, None),
    };

    if path.split('/').any(|seg| seg == "." || seg == "..") {
        return Err(HttpError::BadRequest);
    }

    match path {
        "/" => {
            if query_opt.is_some() {
                return Err(HttpError::NotFound);
            }
            Ok(Route::IndexHtml)
        }
        "/api/snapshot" => {
            let mut store_token: Option<String> = None;
            let mut keepalive = false;
            if let Some(query) = query_opt {
                if query.is_empty() {
                    return Err(HttpError::BadRequest);
                }
                for pair in query.split('&') {
                    let Some((k, v)) = pair.split_once('=') else {
                        return Err(HttpError::BadRequest);
                    };
                    if k.is_empty() || v.is_empty() {
                        return Err(HttpError::BadRequest);
                    }
                    match k {
                        "store" => {
                            if store_token.is_some() {
                                return Err(HttpError::BadRequest);
                            }
                            if !is_valid_opaque_token(v) {
                                return Err(HttpError::InvalidStoreSelection);
                            }
                            store_token = Some(v.to_string());
                        }
                        "keepalive" => {
                            if keepalive || v != "1" {
                                return Err(HttpError::BadRequest);
                            }
                            keepalive = true;
                        }
                        _ => return Err(HttpError::BadRequest),
                    }
                }
            }
            Ok(Route::ApiSnapshot {
                store_token,
                keepalive,
            })
        }
        "/api/detail" => {
            let Some(query) = query_opt else {
                return Err(HttpError::BadRequest);
            };
            if query.is_empty() {
                return Err(HttpError::BadRequest);
            }
            let mut store_token: Option<String> = None;
            let mut run_id: Option<RunId> = None;
            let mut kind: Option<MonitorDetailKind> = None;
            for pair in query.split('&') {
                let Some((k, v)) = pair.split_once('=') else {
                    return Err(HttpError::BadRequest);
                };
                if k.is_empty() || v.is_empty() {
                    return Err(HttpError::BadRequest);
                }
                match k {
                    "store" => {
                        if store_token.is_some() {
                            return Err(HttpError::BadRequest);
                        }
                        if !is_valid_opaque_token(v) {
                            return Err(HttpError::InvalidStoreSelection);
                        }
                        store_token = Some(v.to_string());
                    }
                    "run" => {
                        if run_id.is_some() || !is_safe_display_run_id(v) {
                            return Err(HttpError::BadRequest);
                        }
                        let parsed = RunId::new(v).map_err(|_| HttpError::BadRequest)?;
                        run_id = Some(parsed);
                    }
                    "kind" => {
                        if kind.is_some() {
                            return Err(HttpError::BadRequest);
                        }
                        let parsed = MonitorDetailKind::parse(v).ok_or(HttpError::BadRequest)?;
                        kind = Some(parsed);
                    }
                    _ => return Err(HttpError::BadRequest),
                }
            }
            match (store_token, run_id, kind) {
                (Some(store_token), Some(run_id), Some(kind)) => Ok(Route::ApiDetail {
                    store_token,
                    run_id,
                    kind,
                }),
                _ => Err(HttpError::BadRequest),
            }
        }
        _ => Err(HttpError::NotFound),
    }
}

fn dispatch_route(route: Route, shared: &ServerShared) -> Result<Vec<u8>, HttpError> {
    match route {
        Route::IndexHtml => Ok(build_http_response(
            200,
            "OK",
            "text/html; charset=utf-8",
            &shared.csp_header,
            None,
            MONITOR_HTML.as_bytes(),
        )),
        Route::ApiSnapshot {
            store_token,
            keepalive,
        } => {
            if keepalive {
                // Validate store token if present even on keepalive so cross-root probing fails.
                if let Some(tok) = store_token.as_deref() {
                    let (resolve_res, allowed_keys) = {
                        let mut resolver = shared
                            .resolver
                            .lock()
                            .map_err(|_| HttpError::InternalError)?;
                        resolver.resolve_request(Some(tok))
                    };
                    if let Some(allowed) = allowed_keys {
                        shared.cache.retain_roots(&allowed);
                    }
                    let _ = resolve_res?;
                }
                let body = serde_json::to_vec(&KeepaliveApiResponse {
                    ok: true,
                    keepalive: true,
                    server_time: current_utc_timestamp().as_str().to_string(),
                })
                .map_err(|_| HttpError::InternalError)?;
                return Ok(build_http_response(
                    200,
                    "OK",
                    "application/json; charset=utf-8",
                    &shared.csp_header,
                    None,
                    &body,
                ));
            }

            let (resolve_res, allowed_keys) = {
                let mut resolver = shared
                    .resolver
                    .lock()
                    .map_err(|_| HttpError::InternalError)?;
                resolver.resolve_request(store_token.as_deref())
            };
            if let Some(allowed) = allowed_keys {
                shared.cache.retain_roots(&allowed);
            }
            let selection = resolve_res?;

            let (snapshot, served_from_cache, cache_age_ms) = match selection.target_root.as_deref()
            {
                Some(root) => {
                    let (snap, hit, age_ms) = shared
                        .cache
                        .get_or_refresh(root)
                        .map_err(|_| HttpError::InternalError)?;
                    (Some(snap), hit, age_ms)
                }
                None => (None, false, 0),
            };

            let payload = SnapshotApiResponse {
                ok: true,
                server_time: current_utc_timestamp().as_str().to_string(),
                store_binding_mode: selection.binding_mode,
                selection_required: selection.selection_required,
                active_store: selection.active_store,
                known_stores: selection.known_stores,
                known_stores_degraded: selection.known_stores_degraded,
                served_from_cache,
                cache_age_ms,
                snapshot: snapshot.as_deref(),
            };
            let body = serde_json::to_vec(&payload).map_err(|_| HttpError::InternalError)?;
            Ok(build_http_response(
                200,
                "OK",
                "application/json; charset=utf-8",
                &shared.csp_header,
                None,
                &body,
            ))
        }
        Route::ApiDetail {
            store_token,
            run_id,
            kind,
        } => {
            let (resolve_res, allowed_keys) = {
                let mut resolver = shared
                    .resolver
                    .lock()
                    .map_err(|_| HttpError::InternalError)?;
                resolver.resolve_request(Some(&store_token))
            };
            if let Some(allowed) = allowed_keys {
                shared.cache.retain_roots(&allowed);
            }
            let selection = resolve_res?;
            let (Some(root), Some(active_store)) = (selection.target_root, selection.active_store)
            else {
                return Err(HttpError::InvalidStoreSelection);
            };

            // Resolve visibility against a fresh snapshot of the latest validated store root
            // (never reusing cached cross-root or stale detail responses).
            let snapshot = match query_monitor_snapshot(&root, DEFAULT_MONITOR_SNAPSHOT_LIMIT) {
                Ok(snap) => snap,
                Err(ProtocolError::UnsafePath { .. }) => {
                    return Err(HttpError::InvalidStoreSelection);
                }
                Err(_) => return Err(HttpError::InternalError),
            };
            if !snapshot.store_exists || !snapshot.runs.iter().any(|r| r.run_id == run_id.as_str())
            {
                return Err(HttpError::NotFound);
            }

            let detail = match query_monitor_run_detail(&root, &run_id, kind) {
                Ok(d) => d,
                Err(ProtocolError::RunNotFound { .. }) => return Err(HttpError::NotFound),
                Err(ProtocolError::UnsafePath { .. }) => {
                    return Err(HttpError::InvalidStoreSelection);
                }
                Err(ProtocolError::InvalidIdentifier { .. }) => return Err(HttpError::BadRequest),
                Err(_) => return Err(HttpError::InternalError),
            };

            let payload = DetailApiResponse {
                ok: true,
                schema: MONITOR_DETAIL_SCHEMA,
                server_time: current_utc_timestamp().as_str().to_string(),
                store_binding_mode: selection.binding_mode,
                active_store,
                run_id: run_id.to_string(),
                kind,
                detail,
            };
            let body = serde_json::to_vec(&payload).map_err(|_| HttpError::InternalError)?;
            if body.len() > MAX_DETAIL_RESPONSE_BYTES {
                return Err(HttpError::InternalError);
            }
            Ok(build_http_response(
                200,
                "OK",
                "application/json; charset=utf-8",
                &shared.csp_header,
                None,
                &body,
            ))
        }
    }
}

/// Starts a `MonitorWebServer` using the exact shared CLI routing logic (`parse_monitor_args`),
/// prints the local URL via `on_url`, optionally launches the browser via `launcher` when
/// `!no_open`, and returns the live `MonitorServerHandle` for tests or caller waiting.
pub fn start_monitor_web_routed_with_deps<U, L>(
    args: &[&str],
    explicit_store_root: Option<&Path>,
    cwd: &Path,
    home_dir: Option<PathBuf>,
    config: MonitorServerConfig,
    on_url: U,
    launcher: L,
) -> Result<(MonitorServerHandle, Option<LaunchOutcome>), &'static str>
where
    U: FnOnce(&str),
    L: FnOnce(&str, Option<&Path>) -> LaunchOutcome,
{
    let mode = parse_monitor_args(args)?;
    let MonitorCliMode::Web { no_open } = mode else {
        return Err("not_web_mode");
    };

    let store_mode = match explicit_store_root {
        Some(root) => MonitorStoreMode::Explicit(root.to_path_buf()),
        None => MonitorStoreMode::AutoCwd {
            cwd: cwd.to_path_buf(),
            home_dir,
        },
    };

    let server = MonitorWebServer::bind(store_mode, config)?;
    let url = server.url().to_string();
    let handle = server.spawn()?;
    on_url(&url);

    let outcome = if no_open {
        None
    } else {
        Some(launcher(&url, explicit_store_root))
    };

    Ok((handle, outcome))
}

/// Production CLI entrypoint for `pairtern [--store-root <DIR>] monitor [--no-open]`.
pub fn run_monitor_web_cli(
    args: &[&str],
    explicit_store_root: Option<&Path>,
    cwd: &Path,
) -> Result<(), &'static str> {
    let home_dir = resolve_user_home_dir();
    let (handle, outcome) = start_monitor_web_routed_with_deps(
        args,
        explicit_store_root,
        cwd,
        home_dir,
        MonitorServerConfig::default(),
        |url| {
            println!("{url}");
            let _ = io::stdout().flush();
        },
        launch_monitor_browser,
    )?;

    if let Some(LaunchOutcome::ManualFallback { message, .. }) = outcome {
        eprintln!("{message}");
    }

    handle.join();
    Ok(())
}
