#![cfg(windows)]
#![forbid(unsafe_code)]

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use pairtern::development::Proposal;
use pairtern::monitor::{
    MonitorActor, MonitorAggregator, MonitorEventKind, MonitorMeta, MonitorStage,
    NormalizedMonitorEvent, query_monitor_snapshot,
};
use pairtern::monitor_storage::{
    AliveLockGuard, write_monitor_live_atomic, write_monitor_meta_once,
};
use pairtern::monitor_stores::register_known_store_sync;
use pairtern::monitor_web::{
    DEFAULT_REQUEST_DEADLINE, MAX_REQUEST_HEADER_BYTES, MONITOR_HTML, MonitorServerConfig,
    MonitorStoreMode, MonitorWebServer, extract_tag_sha256_base64, monitor_csp_header,
};
use pairtern::native::execute_proposal_monitored_with_deps;
use pairtern::trusted::{OriginBinding, TransportObservation};
use pairtern::{
    ACK_FILE, ARTIFACT_FILE, ARTIFACTS_DIR_NAME, AckRecord, CLAIM_FILE, ClaimRecord, DELIVERY_FILE,
    DeliveryRecord, HostContext, HostDispatchResult, INTENT_FILE, MessageId, NonEmptyText,
    NotificationIntentRecord, NotificationReceiptRecord, NotificationReceiptStatus,
    PROTOCOL_VERSION, RECEIPT_FILE, RESOLUTION_FILE, RUN_FILE, RUNS_DIR_NAME, ResolutionDecision,
    ResolutionRecord, RunId, RunRecord, SIMULATED_TASK_ID, STORE_DIR_NAME, SafeReasonCode,
    SimulationScenario, TaskId, ThreadId, Timestamp, compute_sha256_digest, execute_simulated_task,
    fixed_task_input_digest, notification_dir,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const ORIGIN_UUID: &str = "11111111-2222-4333-8444-555555555555";
static SEQ: AtomicU64 = AtomicU64::new(1);

struct ScopedDir(PathBuf);

impl ScopedDir {
    fn new(label: &str) -> Self {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..512 {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("pairtern-mon-web-{label}-{pid}-{n}"));
            if fs::create_dir(&dir).is_ok() {
                return Self(dir);
            }
        }
        panic!("failed to create temp dir");
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScopedDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct RawHttpResponse {
    status: u16,
    headers: String,
    body: String,
}

fn send_raw_http(port: u16, raw_request: &[u8]) -> RawHttpResponse {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect loopback");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(raw_request).unwrap();
    let _ = stream.flush();

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8(raw).expect("valid utf8 http response");
    let (headers, body) = text.split_once("\r\n\r\n").expect("valid http delimiter");
    let status = headers
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u16>()
        .unwrap();
    RawHttpResponse {
        status,
        headers: headers.to_string(),
        body: body.to_string(),
    }
}

fn valid_get(port: u16, target: &str) -> RawHttpResponse {
    let req =
        format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    send_raw_http(port, req.as_bytes())
}

fn extract_header_value<'a>(headers: &'a str, target_name: &str) -> Option<&'a str> {
    for line in headers.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case(target_name)
        {
            return Some(value.trim());
        }
    }
    None
}

fn independent_base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };
        out.push(ALPHABET[(b0 >> 2) as usize] as char);
        out.push(ALPHABET[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(((b1 & 0x0F) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(b2 & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn independent_lf_hash_for_tag(html: &str, open_tag: &str, close_tag: &str) -> String {
    let start = html.find(open_tag).expect("open tag present") + open_tag.len();
    let rest = &html[start..];
    let end = rest.find(close_tag).expect("close tag present");
    assert!(
        !rest[end + close_tag.len()..].contains(open_tag),
        "duplicate tag found"
    );
    let normalized = rest[..end].replace("\r\n", "\n").replace('\r', "\n");
    let digest = Sha256::digest(normalized.as_bytes());
    independent_base64(&digest)
}

fn assert_security_headers(headers: &str) {
    let lower = headers.to_ascii_lowercase();
    assert!(
        lower.contains("cache-control: no-store"),
        "missing no-store"
    );
    assert!(
        lower.contains("x-content-type-options: nosniff"),
        "missing nosniff"
    );
    assert!(
        lower.contains("x-frame-options: deny"),
        "missing x-frame-options"
    );
    assert!(
        lower.contains("content-security-policy:"),
        "missing csp header"
    );
    assert!(
        !lower.contains("access-control-"),
        "CORS headers are strictly forbidden: {headers}"
    );
}

fn seed_run(
    store: &Path,
    run_id_str: &str,
    created_at: &str,
    scenario: SimulationScenario,
    decision: Option<ResolutionDecision>,
    with_ack: bool,
) -> (RunRecord, DeliveryRecord) {
    let run_id = RunId::new(run_id_str).unwrap();
    let run_dir = store
        .join(STORE_DIR_NAME)
        .join(RUNS_DIR_NAME)
        .join(run_id.as_str());
    fs::create_dir_all(&run_dir).unwrap();
    let ts = Timestamp::new(created_at).unwrap();
    let run = RunRecord {
        version: PROTOCOL_VERSION,
        run_id: run_id.clone(),
        task_id: TaskId::new(SIMULATED_TASK_ID).unwrap(),
        origin_thread_id: ThreadId::new(ORIGIN_UUID).unwrap(),
        input_digest: fixed_task_input_digest(),
        created_at: ts.clone(),
    };
    fs::write(
        run_dir.join(RUN_FILE),
        serde_json::to_vec_pretty(&run).unwrap(),
    )
    .unwrap();

    let msg = MessageId::new("msg-web-1").unwrap();
    let art = execute_simulated_task(
        scenario,
        &run.run_id,
        &run.task_id,
        &run.origin_thread_id,
        &msg,
        &run.input_digest,
        ts.clone(),
    );
    let art_dir = store
        .join(STORE_DIR_NAME)
        .join(ARTIFACTS_DIR_NAME)
        .join(run.run_id.as_str());
    fs::create_dir_all(&art_dir).unwrap();
    let mut art_bytes = serde_json::to_vec_pretty(&art).unwrap();
    art_bytes.push(b'\n');
    let payload_digest = compute_sha256_digest(&art_bytes);
    fs::write(art_dir.join(ARTIFACT_FILE), art_bytes).unwrap();

    let del = DeliveryRecord {
        version: PROTOCOL_VERSION,
        run_id: run.run_id.clone(),
        task_id: run.task_id.clone(),
        origin_thread_id: run.origin_thread_id.clone(),
        input_digest: run.input_digest.clone(),
        message_id: msg,
        outcome: art.outcome,
        payload_digest,
        delivered_at: ts.clone(),
    };
    fs::write(
        run_dir.join(DELIVERY_FILE),
        serde_json::to_vec_pretty(&del).unwrap(),
    )
    .unwrap();

    if let Some(dec) = decision {
        let claim = ClaimRecord {
            version: PROTOCOL_VERSION,
            run_id: del.run_id.clone(),
            task_id: del.task_id.clone(),
            origin_thread_id: del.origin_thread_id.clone(),
            message_id: del.message_id.clone(),
            delivery_outcome: del.outcome,
            payload_digest: del.payload_digest.clone(),
            claimed_at: ts.clone(),
        };
        fs::write(
            run_dir.join(CLAIM_FILE),
            serde_json::to_vec_pretty(&claim).unwrap(),
        )
        .unwrap();
        let res = ResolutionRecord {
            version: PROTOCOL_VERSION,
            run_id: del.run_id.clone(),
            task_id: del.task_id.clone(),
            origin_thread_id: del.origin_thread_id.clone(),
            message_id: del.message_id.clone(),
            delivery_outcome: del.outcome,
            payload_digest: del.payload_digest.clone(),
            decision: dec,
            reason: NonEmptyText::new("SECRET_REVIEW_REASON_DO_NOT_SHOW").unwrap(),
            evidence: NonEmptyText::new("SECRET_REVIEW_EVIDENCE_DO_NOT_SHOW").unwrap(),
            resolved_at: ts.clone(),
        };
        fs::write(
            run_dir.join(RESOLUTION_FILE),
            serde_json::to_vec_pretty(&res).unwrap(),
        )
        .unwrap();

        if with_ack {
            let ack = AckRecord {
                version: PROTOCOL_VERSION,
                run_id: res.run_id.clone(),
                task_id: res.task_id.clone(),
                origin_thread_id: res.origin_thread_id.clone(),
                message_id: res.message_id.clone(),
                payload_digest: res.payload_digest.clone(),
                resolution_decision: res.decision,
                resolved_at: res.resolved_at.clone(),
                acknowledged_at: ts,
            };
            fs::write(
                run_dir.join(ACK_FILE),
                serde_json::to_vec_pretty(&ack).unwrap(),
            )
            .unwrap();
        }
    }

    (run, del)
}

#[test]
fn p2_01_02_03_04_05_http_security_matrix() {
    let fx = ScopedDir::new("sec-matrix");
    let store = fx.path().join("store");
    fs::create_dir_all(&store).unwrap();
    let _ = seed_run(
        &store,
        "web-sec-01",
        "2026-04-01T10:00:00Z",
        SimulationScenario::Correct,
        Some(ResolutionDecision::Accepted),
        true,
    );

    let server = MonitorWebServer::bind(
        MonitorStoreMode::Explicit(store.clone()),
        MonitorServerConfig::default(),
    )
    .expect("bind loopback server")
    .spawn()
    .expect("spawn server");

    // P2-01: IPv4 loopback random ephemeral port.
    assert!(server.addr().ip().is_loopback());
    assert!(server.addr().is_ipv4());
    assert!(server.port() > 0);
    assert_eq!(server.url(), format!("http://127.0.0.1:{}/", server.port()));

    let port = server.port();

    // Valid GET / and GET /api/snapshot with exact same-origin headers.
    let r_html = valid_get(port, "/");
    assert_eq!(r_html.status, 200);
    assert_security_headers(&r_html.headers);
    assert!(r_html.body.contains("PairTern 本地看板"));

    let r_api = send_raw_http(
        port,
        format!(
            "GET /api/snapshot HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nSec-Fetch-Site: same-origin\r\n\r\n"
        )
        .as_bytes(),
    );
    assert_eq!(r_api.status, 200);
    assert_security_headers(&r_api.headers);
    let snap_val: Value = serde_json::from_str(&r_api.body).unwrap();
    assert_eq!(snap_val["ok"], true);
    assert_eq!(snap_val["snapshot"]["total_runs"], 1);
    assert!(!r_api.body.contains("SECRET_REVIEW_REASON_DO_NOT_SHOW"));

    let r_none = send_raw_http(
        port,
        format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nSec-Fetch-Site: none\r\n\r\n")
            .as_bytes(),
    );
    assert_eq!(r_none.status, 200);

    // P2-02: Non-GET returns 405 with Allow: GET; request bodies & framing conflicts rejected.
    for method in ["POST", "PUT", "DELETE", "PATCH", "HEAD", "OPTIONS"] {
        let resp = send_raw_http(
            port,
            format!("{method} /api/snapshot HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes(),
        );
        assert_eq!(resp.status, 405, "expected 405 for {method}");
        assert!(resp.headers.contains("Allow: GET"));
        assert_security_headers(&resp.headers);
    }

    let r_body_cl = send_raw_http(
        port,
        format!(
            "GET /api/snapshot HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 4\r\n\r\ntest"
        )
        .as_bytes(),
    );
    assert_eq!(r_body_cl.status, 400);

    let r_te = send_raw_http(
        port,
        format!(
            "GET /api/snapshot HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"
        )
        .as_bytes(),
    );
    assert_eq!(r_te.status, 400);

    let r_cl_te = send_raw_http(
        port,
        format!(
            "POST /api/snapshot HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 0\r\nTransfer-Encoding: chunked\r\n\r\n"
        )
        .as_bytes(),
    );
    assert_eq!(r_cl_te.status, 400);

    let r_smuggled = send_raw_http(
        port,
        format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\nSMUGGLED").as_bytes(),
    );
    assert_eq!(r_smuggled.status, 400);

    // P2-03: Missing/duplicate Host rejected (400), malicious Host rejected (403) without echoing Host.
    let r_no_host = send_raw_http(port, b"GET / HTTP/1.1\r\n\r\n");
    assert_eq!(r_no_host.status, 400);

    let r_dup_host = send_raw_http(
        port,
        format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nHost: 127.0.0.1:{port}\r\n\r\n")
            .as_bytes(),
    );
    assert_eq!(r_dup_host.status, 400);

    for bad_host in [
        "evil-canary.example".to_string(),
        format!("localhost:{port}"),
        "127.0.0.1".to_string(),
        "127.0.0.1:65530".to_string(),
    ] {
        let resp = send_raw_http(
            port,
            format!("GET / HTTP/1.1\r\nHost: {bad_host}\r\n\r\n").as_bytes(),
        );
        assert_eq!(resp.status, 403, "expected 403 for Host {bad_host}");
        assert!(!resp.body.contains(&bad_host));
        assert_security_headers(&resp.headers);
    }

    // P2-04: Illegal Origin or cross-site Fetch Metadata -> 403, zero CORS.
    for bad_origin in [
        "http://evil.example",
        "null",
        &format!("http://localhost:{port}"),
        &format!("https://127.0.0.1:{port}"),
    ] {
        let resp = send_raw_http(
            port,
            format!(
                "GET /api/snapshot HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: {bad_origin}\r\n\r\n"
            )
            .as_bytes(),
        );
        assert_eq!(resp.status, 403, "expected 403 for Origin {bad_origin}");
        assert_security_headers(&resp.headers);
    }
    for bad_sfs in ["cross-site", "same-site"] {
        let resp = send_raw_http(
            port,
            format!(
                "GET /api/snapshot HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nSec-Fetch-Site: {bad_sfs}\r\n\r\n"
            )
            .as_bytes(),
        );
        assert_eq!(
            resp.status, 403,
            "expected 403 for Sec-Fetch-Site {bad_sfs}"
        );
        assert_security_headers(&resp.headers);
    }

    // P2-05: Only `/` and `/api/snapshot` allowed; path traversal & arbitrary params rejected.
    for bad_target in [
        "/Cargo.toml",
        "/assets/monitor.html",
        "/../Cargo.toml",
        "/%2e%2e/Cargo.toml",
        "/api/snapshot/extra",
        "/?file=Cargo.toml",
        "/api/snapshot?path=C:/Windows/win.ini",
        "/api/snapshot?store=st_0000000000000000",
        "/api/snapshot?store=..\\other",
        "/api/snapshot?keepalive=2",
    ] {
        let resp = valid_get(port, bad_target);
        assert!(
            matches!(resp.status, 400 | 403 | 404),
            "unexpected status {} for target {bad_target}",
            resp.status
        );
        assert!(!resp.body.contains("Cargo.toml"));
        assert!(!resp.body.contains("win.ini"));
    }

    server.shutdown();
    server.join();
}

#[test]
fn p2_06_header_limit_slowloris_deadline_concurrency_cap_and_invalid_no_extend() {
    let fx = ScopedDir::new("p2-06");
    let store = fx.path().join("store");
    fs::create_dir_all(&store).unwrap();

    // 1. Header > 4096 bytes -> 431, slow-loris -> 408, 9th connection -> 503.
    let server = MonitorWebServer::bind(
        MonitorStoreMode::Explicit(store.clone()),
        MonitorServerConfig {
            initial_connect_timeout: Duration::from_secs(15),
            idle_timeout: Duration::from_secs(15),
            request_deadline: Duration::from_millis(600),
            max_connections: 8,
            ..MonitorServerConfig::default()
        },
    )
    .unwrap()
    .spawn()
    .unwrap();
    let port = server.port();

    let big_val = "x".repeat(MAX_REQUEST_HEADER_BYTES + 128);
    let r_big = send_raw_http(
        port,
        format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Pad: {big_val}\r\n\r\n").as_bytes(),
    );
    assert_eq!(r_big.status, 431);

    // Slow-loris: send partial header and stall past request_deadline (600ms).
    let slow_start = Instant::now();
    let mut slow_stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    slow_stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    slow_stream.write_all(b"GET / HTTP/1.1\r\n").unwrap();
    let mut slow_buf = Vec::new();
    slow_stream.read_to_end(&mut slow_buf).unwrap();
    let slow_text = String::from_utf8(slow_buf).unwrap();
    assert!(slow_text.starts_with("HTTP/1.1 408 "));
    assert!(slow_start.elapsed() < Duration::from_secs(2));

    // Concurrency cap: occupy 8 connections simultaneously, 9th must get 503.
    let mut held = Vec::new();
    for _ in 0..8 {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(b"GET / HTTP/1.1\r\n").unwrap();
        held.push(s);
    }
    thread::sleep(Duration::from_millis(80));
    let ninth = valid_get(port, "/");
    assert_eq!(ninth.status, 503);
    drop(held);

    server.shutdown();
    server.join();

    // 2. Invalid requests MUST NOT extend initial timeout.
    let short_srv = MonitorWebServer::bind(
        MonitorStoreMode::Explicit(store),
        MonitorServerConfig {
            initial_connect_timeout: Duration::from_millis(350),
            idle_timeout: Duration::from_secs(10),
            request_deadline: Duration::from_millis(500),
            ..MonitorServerConfig::default()
        },
    )
    .unwrap()
    .spawn()
    .unwrap();
    let short_port = short_srv.port();
    let start = Instant::now();

    let short_addr = SocketAddr::from(([127, 0, 0, 1], short_port));
    for _ in 0..5 {
        let _ = TcpStream::connect_timeout(&short_addr, Duration::from_millis(100)).map(|mut s| {
            let _ = s.write_all(b"POST / HTTP/1.1\r\nHost: evil.example\r\n\r\n");
            let mut tmp = Vec::new();
            let _ = s.read_to_end(&mut tmp);
        });
        thread::sleep(Duration::from_millis(90));
    }

    short_srv.join();
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "invalid requests must not extend server lifetime"
    );
}

#[test]
fn p2_07_08_csp_hash_offline_html_and_xss_control_text_safety() {
    let csp = monitor_csp_header();
    assert!(csp.contains("default-src 'none'"));
    assert!(csp.contains("connect-src 'self'"));
    assert!(csp.contains("frame-ancestors 'none'"));
    assert!(csp.contains("base-uri 'none'"));
    assert!(!csp.contains("unsafe-inline"));
    assert!(!csp.contains("unsafe-eval"));

    let script_hash = extract_tag_sha256_base64(MONITOR_HTML, "<script>", "</script>")
        .expect("single script block hash");
    let style_hash = extract_tag_sha256_base64(MONITOR_HTML, "<style>", "</style>")
        .expect("single style block hash");
    let independent_script_hash =
        independent_lf_hash_for_tag(MONITOR_HTML, "<script>", "</script>");
    let independent_style_hash = independent_lf_hash_for_tag(MONITOR_HTML, "<style>", "</style>");
    assert_eq!(script_hash, independent_script_hash);
    assert_eq!(style_hash, independent_style_hash);
    assert!(csp.contains(&format!("script-src 'sha256-{independent_script_hash}'")));
    assert!(csp.contains(&format!("style-src 'sha256-{independent_style_hash}'")));

    // P2-08: Strict offline single-page HTML without external URLs, CDNs, or unsafe DOM sinks.
    for forbidden in [
        "http://",
        "https://",
        "fonts.googleapis",
        "cdn.",
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "document.write",
        "eval(",
        " style=\"",
    ] {
        assert!(
            !MONITOR_HTML.contains(forbidden),
            "monitor.html must not contain '{forbidden}'"
        );
    }

    // P2-12: Visibility pause, lightweight keepalive, and frozen-server reopen prompt present.
    assert!(MONITOR_HTML.contains("visibilitychange"));
    assert!(MONITOR_HTML.contains("/api/snapshot?keepalive=1"));
    assert!(MONITOR_HTML.contains("请重新双击"));
    assert!(MONITOR_HTML.contains("并非实时状态"));

    // P2-07: XSS tags and control characters in sidecar metadata/events stay inert JSON text.
    let fx = ScopedDir::new("p2-07-xss");
    let store = fx.path().join("store");
    fs::create_dir_all(&store).unwrap();
    let (run, _) = seed_run(
        &store,
        "xss-safe-01",
        "2026-04-01T10:00:00Z",
        SimulationScenario::Correct,
        None,
        false,
    );
    let ts = Timestamp::new("2026-04-01T10:00:01Z").unwrap();
    let meta = MonitorMeta::new(
        run.run_id.clone(),
        "develop",
        MonitorActor::sanitized("orch", "<script>alert(1)</script>\x1b[31m", None),
        MonitorActor::sanitized("exec", "<img src=x onerror=alert(2)>\u{202E}", None),
        None,
        None,
        Some(120),
        ts.clone(),
    );
    write_monitor_meta_once(&store, &meta).unwrap();
    let mut agg = MonitorAggregator::new(run.run_id, ts.clone());
    agg.record_event(NormalizedMonitorEvent::new(
        ts,
        MonitorEventKind::Agent,
        "<svg onload=alert(3)>\x07\x1b[2J",
        None,
    ));
    write_monitor_live_atomic(&store, &agg.snapshot_live()).unwrap();

    let server = MonitorWebServer::bind(
        MonitorStoreMode::Explicit(store),
        MonitorServerConfig::default(),
    )
    .unwrap()
    .spawn()
    .unwrap();

    let index_resp = valid_get(server.port(), "/");
    assert_eq!(index_resp.status, 200);
    assert_security_headers(&index_resp.headers);
    let live_csp = extract_header_value(&index_resp.headers, "content-security-policy")
        .expect("GET / must include Content-Security-Policy header");
    let live_script_hash = independent_lf_hash_for_tag(&index_resp.body, "<script>", "</script>");
    let live_style_hash = independent_lf_hash_for_tag(&index_resp.body, "<style>", "</style>");
    assert!(live_csp.contains(&format!("script-src 'sha256-{live_script_hash}'")));
    assert!(live_csp.contains(&format!("style-src 'sha256-{live_style_hash}'")));
    assert!(!live_csp.contains("unsafe-inline"));
    assert!(!live_csp.contains("unsafe-eval"));

    let resp = valid_get(server.port(), "/api/snapshot");
    assert_eq!(resp.status, 200);
    assert_security_headers(&resp.headers);
    assert!(!resp.body.contains('\x1b'));
    assert!(!resp.body.contains('\x07'));
    assert!(!resp.body.contains('\u{202E}'));
    let v: Value = serde_json::from_str(&resp.body).unwrap();
    assert_eq!(
        v["snapshot"]["runs"][0]["orchestrator"]["label"],
        "<script>alert(1)</script>"
    );

    server.shutdown();
    server.join();
}

#[test]
fn p2_11_12_initial_and_idle_auto_shutdown_port_release_and_keepalive() {
    let fx = ScopedDir::new("p2-11-timers");
    let store = fx.path().join("store");
    fs::create_dir_all(&store).unwrap();

    // 1. Initial connection timeout auto-exits and frees port.
    let s1 = MonitorWebServer::bind(
        MonitorStoreMode::Explicit(store.clone()),
        MonitorServerConfig {
            initial_connect_timeout: Duration::from_millis(250),
            idle_timeout: Duration::from_secs(5),
            ..MonitorServerConfig::default()
        },
    )
    .unwrap()
    .spawn()
    .unwrap();
    let port1 = s1.port();
    let t0 = Instant::now();
    s1.join();
    assert!(t0.elapsed() < Duration::from_secs(2));
    assert!(
        TcpStream::connect(("127.0.0.1", port1)).is_err(),
        "port must be released after initial timeout exit"
    );

    // 2. Keepalive extends idle timer without triggering full snapshot scan, then idle exits cleanly.
    let s2 = MonitorWebServer::bind(
        MonitorStoreMode::Explicit(store),
        MonitorServerConfig {
            initial_connect_timeout: Duration::from_secs(5),
            idle_timeout: Duration::from_millis(400),
            ..MonitorServerConfig::default()
        },
    )
    .unwrap()
    .spawn()
    .unwrap();
    let port2 = s2.port();

    let r_idx = valid_get(port2, "/");
    assert_eq!(r_idx.status, 200);
    assert_eq!(s2.scan_count(), 0);

    thread::sleep(Duration::from_millis(220));
    let r_ka = valid_get(port2, "/api/snapshot?keepalive=1");
    assert_eq!(r_ka.status, 200);
    let ka_val: Value = serde_json::from_str(&r_ka.body).unwrap();
    assert_eq!(ka_val["keepalive"], true);
    assert_eq!(
        s2.scan_count(),
        0,
        "keepalive must NOT run full snapshot scan"
    );

    thread::sleep(Duration::from_millis(220));
    let r_ka2 = valid_get(port2, "/api/snapshot?keepalive=1");
    assert_eq!(r_ka2.status, 200);

    // Stop activity -> server must exit after idle_timeout (~400ms) and free port.
    let t_idle = Instant::now();
    s2.join();
    assert!(t_idle.elapsed() >= Duration::from_millis(350));
    assert!(t_idle.elapsed() < Duration::from_secs(3));
    assert!(
        TcpStream::connect(("127.0.0.1", port2)).is_err(),
        "port must be released after idle exit"
    );
}

#[test]
fn p2_13_closing_monitor_does_not_affect_background_worker_completion() {
    let fx = ScopedDir::new("p2-13");
    let store = fx.path().join("store");
    fs::create_dir_all(&store).unwrap();
    let origin = OriginBinding::resolve(Some(ORIGIN_UUID)).unwrap();
    let run_id = RunId::new("p213-detach-01").unwrap();

    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();

    let store_worker = store.clone();
    let rid_worker = run_id.clone();
    let worker_handle = thread::spawn(move || {
        execute_proposal_monitored_with_deps(
            &store_worker,
            &origin,
            rid_worker,
            "develop",
            "Long running substitute task",
            MonitorActor::sanitized("codex", "Codex", None),
            MonitorActor::sanitized("gemini", "Gemini", Some("gemini-4-neon-high")),
            move |_prompt, _sink| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
                Ok(Proposal {
                    text: "finished while monitor closed".to_string(),
                    model: "gemini-4-neon-high".to_string(),
                    total_tokens: Some(15),
                })
            },
            |_req| TransportObservation::CleanExit,
        )
    });

    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("worker started");

    // Open monitor, observe running task, then CLOSE monitor completely while worker is still running.
    let srv1 = MonitorWebServer::bind(
        MonitorStoreMode::Explicit(store.clone()),
        MonitorServerConfig::default(),
    )
    .unwrap()
    .spawn()
    .unwrap();
    let r1 = valid_get(srv1.port(), "/api/snapshot");
    assert_eq!(r1.status, 200);
    let v1: Value = serde_json::from_str(&r1.body).unwrap();
    assert_eq!(v1["snapshot"]["runs"][0]["run_id"], run_id.as_str());
    assert_eq!(v1["snapshot"]["runs"][0]["formal_state"], "created");
    srv1.shutdown();
    srv1.join();

    // Release worker while monitor is completely closed.
    release_tx.send(()).unwrap();
    let report = worker_handle
        .join()
        .expect("worker join")
        .expect("worker succeeded while monitor closed");
    assert!(report.notification_accepted());

    // Reopen monitor and verify terminal delivery & notification state.
    let srv2 = MonitorWebServer::bind(
        MonitorStoreMode::Explicit(store),
        MonitorServerConfig::default(),
    )
    .unwrap()
    .spawn()
    .unwrap();
    let r2 = valid_get(srv2.port(), "/api/snapshot");
    assert_eq!(r2.status, 200);
    let v2: Value = serde_json::from_str(&r2.body).unwrap();
    assert_eq!(v2["snapshot"]["runs"][0]["formal_state"], "awaiting_review");
    assert_eq!(
        v2["snapshot"]["runs"][0]["notification"]["status"],
        "accepted"
    );

    srv2.shutdown();
    srv2.join();
}

#[test]
fn p2_14_16_17_states_three_actor_sets_cache_coalescing_root_isolation_and_degraded() {
    let fx = ScopedDir::new("p2-14-17");
    let home = fx.path().join("home");
    let store_a = fx.path().join("store-a");
    let store_b = fx.path().join("store-b");
    let bare_cwd = fx.path().join("empty-cwd");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&store_a).unwrap();
    fs::create_dir_all(&store_b).unwrap();
    fs::create_dir_all(&bare_cwd).unwrap();

    // Seed 55 history runs in store_a (>50 to exercise truncation) plus key states & 3 actor sets.
    for i in 0..52u32 {
        let _ = seed_run(
            &store_a,
            &format!("hist-{i:03}"),
            &format!("2026-04-01T08:{:02}:{:02}Z", i / 60, i % 60),
            SimulationScenario::Correct,
            Some(ResolutionDecision::Accepted),
            true,
        );
    }

    // 3 decisions: accepted, rejected (ack_pending), failure_explained.
    let (r_rej, _) = seed_run(
        &store_a,
        "state-ack-pending-01",
        "2026-04-01T10:01:00Z",
        SimulationScenario::Flawed,
        Some(ResolutionDecision::Rejected),
        false,
    );
    let _ = seed_run(
        &store_a,
        "state-fail-exp-01",
        "2026-04-01T10:02:00Z",
        SimulationScenario::Failure,
        Some(ResolutionDecision::FailureExplained),
        true,
    );

    // Notification conflict fixture on awaiting_review run.
    let (r_conf, d_conf) = seed_run(
        &store_a,
        "state-notif-conflict-01",
        "2026-04-01T10:03:00Z",
        SimulationScenario::Correct,
        None,
        false,
    );
    let host_ctx = HostContext::new(ORIGIN_UUID, ORIGIN_UUID).unwrap();
    let notif_dir = notification_dir(&store_a, &r_conf.run_id);
    fs::create_dir_all(&notif_dir).unwrap();
    let intent = NotificationIntentRecord::new(
        &r_conf,
        &d_conf,
        &host_ctx,
        Timestamp::new("2026-04-01T10:03:01Z").unwrap(),
    )
    .unwrap();
    fs::write(
        notif_dir.join(INTENT_FILE),
        serde_json::to_vec_pretty(&intent).unwrap(),
    )
    .unwrap();
    let rec = NotificationReceiptRecord::from_dispatch_result(
        &intent,
        &HostDispatchResult::Rejected {
            reason_code: SafeReasonCode::queue_rejected(),
            elapsed_ms: 1,
        },
        Timestamp::new("2026-04-01T10:03:02Z").unwrap(),
    );
    let rec_bytes = serde_json::to_vec_pretty(&rec).unwrap();
    let rec_digest = compute_sha256_digest(&rec_bytes);
    fs::write(notif_dir.join(RECEIPT_FILE), &rec_bytes).unwrap();
    let conflict_json = json!({
        "version": 1,
        "event_id": intent.event_id.as_str(),
        "run_id": r_conf.run_id.as_str(),
        "origin_thread_id": intent.origin_thread_id.as_str(),
        "origin_session_uuid": intent.origin_session_uuid.as_str(),
        "colliding_receipt_digest": rec_digest.as_str(),
        "observed_status": NotificationReceiptStatus::Accepted,
        "observed_uncertain_reason": null,
        "observed_reason_code": "accepted",
        "observed_elapsed_ms": 5,
        "recorded_at": "2026-04-01T10:03:03Z"
    });
    fs::write(
        notif_dir.join("receipt_conflict.json"),
        serde_json::to_vec_pretty(&conflict_json).unwrap(),
    )
    .unwrap();

    // Seed 3 distinct actor sets (Codex x Gemini, Claude x Codex CLI, unknown x unknown) + silent run + degraded sidecar.
    write_monitor_meta_once(
        &store_a,
        &MonitorMeta::new(
            r_conf.run_id.clone(),
            "develop",
            MonitorActor::sanitized("codex", "Codex", None),
            MonitorActor::sanitized("gemini", "Gemini", Some("gemini-4-neon-high")),
            None,
            None,
            Some(260),
            Timestamp::new("2026-04-01T10:03:00Z").unwrap(),
        ),
    )
    .unwrap();
    let (r_unknown, _) = seed_run(
        &store_a,
        "state-unknown-actors-01",
        "2026-04-01T10:04:00Z",
        SimulationScenario::Correct,
        None,
        false,
    );
    write_monitor_meta_once(
        &store_a,
        &MonitorMeta::new(
            r_unknown.run_id,
            "develop",
            MonitorActor::degraded_unknown(),
            MonitorActor::degraded_unknown(),
            None,
            None,
            None,
            Timestamp::new("2026-04-01T10:04:00Z").unwrap(),
        ),
    )
    .unwrap();
    let run_silent_id = RunId::new("state-silent-01").unwrap();
    let run_silent_dir = store_a
        .join(STORE_DIR_NAME)
        .join(RUNS_DIR_NAME)
        .join(run_silent_id.as_str());
    fs::create_dir_all(&run_silent_dir).unwrap();
    let old_ts = Timestamp::new("2026-04-01T10:00:00Z").unwrap();
    fs::write(
        run_silent_dir.join(RUN_FILE),
        serde_json::to_vec_pretty(&RunRecord {
            version: PROTOCOL_VERSION,
            run_id: run_silent_id.clone(),
            task_id: TaskId::new(SIMULATED_TASK_ID).unwrap(),
            origin_thread_id: ThreadId::new(ORIGIN_UUID).unwrap(),
            input_digest: fixed_task_input_digest(),
            created_at: old_ts.clone(),
        })
        .unwrap(),
    )
    .unwrap();
    let _alive_guard = AliveLockGuard::acquire(&store_a, &run_silent_id).unwrap();
    write_monitor_meta_once(
        &store_a,
        &MonitorMeta::new(
            run_silent_id.clone(),
            "worktree",
            MonitorActor::sanitized("claude", "Claude", Some("claude-opus")),
            MonitorActor::sanitized("codex_cli", "Codex CLI", Some("gpt-5")),
            Some("demo-wt".to_string()),
            Some(&["src/lib.rs".to_string()]),
            Some(600),
            old_ts.clone(),
        ),
    )
    .unwrap();
    let mut agg = MonitorAggregator::new(run_silent_id.clone(), old_ts.clone());
    agg.advance_stage(MonitorStage::Executing, old_ts);
    write_monitor_live_atomic(&store_a, &agg.snapshot_live()).unwrap();

    // Corrupt sidecar on r_rej to verify sidecar_degraded flag.
    let bad_mon_dir = store_a
        .join(STORE_DIR_NAME)
        .join("monitor")
        .join(r_rej.run_id.as_str());
    fs::create_dir_all(&bad_mon_dir).unwrap();
    fs::write(bad_mon_dir.join("live.json"), b"{corrupt").unwrap();

    // Store B has a single distinct run.
    let _ = seed_run(
        &store_b,
        "store-b-only-run",
        "2026-04-01T11:00:00Z",
        SimulationScenario::Correct,
        None,
        false,
    );

    register_known_store_sync(&home, &store_a).unwrap();
    register_known_store_sync(&home, &store_b).unwrap();

    let server = MonitorWebServer::bind(
        MonitorStoreMode::AutoCwd {
            cwd: bare_cwd,
            home_dir: Some(home),
        },
        MonitorServerConfig {
            cache_ttl: Duration::from_secs(3),
            ..MonitorServerConfig::default()
        },
    )
    .unwrap()
    .spawn()
    .unwrap();
    let port = server.port();

    // Fetch known store tokens.
    let r_list = valid_get(port, "/api/snapshot");
    assert_eq!(r_list.status, 200);
    let v_list: Value = serde_json::from_str(&r_list.body).unwrap();
    let stores = v_list["known_stores"].as_array().unwrap();
    let tok_a = stores
        .iter()
        .find(|s| s["path_display"].as_str().unwrap().contains("store-a"))
        .unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();
    let tok_b = stores
        .iter()
        .find(|s| s["path_display"].as_str().unwrap().contains("store-b"))
        .unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();

    // P2-17: 6 concurrent clients requesting store_a share a single disk scan!
    let mut handles = Vec::new();
    for _ in 0..6 {
        let ta = tok_a.clone();
        handles.push(thread::spawn(move || {
            valid_get(port, &format!("/api/snapshot?store={ta}"))
        }));
    }
    let mut first_body = None;
    for h in handles {
        let resp = h.join().unwrap();
        assert_eq!(resp.status, 200);
        if first_body.is_none() {
            first_body = Some(resp.body);
        }
    }
    assert_eq!(
        server.scan_count(),
        1,
        "6 concurrent clients on same root must coalesce into 1 snapshot scan"
    );

    let snap_a_val: Value = serde_json::from_str(&first_body.unwrap()).unwrap();
    let direct_snap_a = query_monitor_snapshot(&store_a, 50).unwrap();
    assert_eq!(snap_a_val["snapshot"]["truncated"], true);
    assert_eq!(
        snap_a_val["snapshot"]["total_runs"].as_u64().unwrap() as usize,
        direct_snap_a.total_runs
    );

    let runs_a = snap_a_val["snapshot"]["runs"].as_array().unwrap();
    let silent_run = runs_a
        .iter()
        .find(|r| r["run_id"] == "state-silent-01")
        .unwrap();
    assert_eq!(silent_run["display_status"], "running_silent");
    assert_eq!(silent_run["orchestrator"]["label"], "Claude");
    assert_eq!(silent_run["executor"]["label"], "Codex CLI");

    let ack_run = runs_a
        .iter()
        .find(|r| r["run_id"] == "state-ack-pending-01")
        .unwrap();
    assert_eq!(ack_run["display_status"], "ack_pending");
    assert_eq!(ack_run["verify_ack_only"], true);
    assert_eq!(ack_run["sidecar_degraded"], true);

    let conf_run = runs_a
        .iter()
        .find(|r| r["run_id"] == "state-notif-conflict-01")
        .unwrap();
    assert_eq!(conf_run["notification"]["status"], "conflict");
    assert_eq!(conf_run["orchestrator"]["label"], "Codex");
    assert_eq!(conf_run["executor"]["label"], "Gemini");

    let unknown_run = runs_a
        .iter()
        .find(|r| r["run_id"] == "state-unknown-actors-01")
        .unwrap();
    assert_eq!(unknown_run["orchestrator"]["label"], "unknown");
    assert_eq!(unknown_run["executor"]["label"], "unknown");

    // P2-17: Per-root cache isolation: store_b returns ONLY store_b's run and increments scan_count to 2.
    let r_b = valid_get(port, &format!("/api/snapshot?store={tok_b}"));
    assert_eq!(r_b.status, 200);
    assert_eq!(server.scan_count(), 2);
    let v_b: Value = serde_json::from_str(&r_b.body).unwrap();
    assert_eq!(v_b["snapshot"]["total_runs"], 1);
    assert_eq!(v_b["snapshot"]["runs"][0]["run_id"], "store-b-only-run");

    server.shutdown();
    server.join();
}

#[test]
fn r2_timeout_stalled_and_fragmented_headers_return_408_within_deadline_and_normal_get_succeeds() {
    assert_eq!(
        DEFAULT_REQUEST_DEADLINE,
        Duration::from_secs(3),
        "production absolute request deadline ceiling must stay 3s"
    );

    let fx = ScopedDir::new("r2-408");
    let store = fx.path().join("store");
    fs::create_dir_all(&store).unwrap();
    let _ = seed_run(
        &store,
        "r2-timeout-ok-01",
        "2026-04-01T12:00:00Z",
        SimulationScenario::Correct,
        None,
        false,
    );

    let server = MonitorWebServer::bind(
        MonitorStoreMode::Explicit(store.clone()),
        MonitorServerConfig {
            initial_connect_timeout: Duration::from_secs(15),
            idle_timeout: Duration::from_secs(15),
            request_deadline: Duration::from_millis(600),
            max_connections: 8,
            ..MonitorServerConfig::default()
        },
    )
    .unwrap()
    .spawn()
    .unwrap();
    let port = server.port();

    // 1. Normal GET works before timeout tests.
    let ok_before = valid_get(port, "/api/snapshot");
    assert_eq!(ok_before.status, 200);

    // 2. Stalled incomplete header -> 408 Request Timeout, actual EOF close, within absolute budget.
    for _ in 0..3 {
        let start = Instant::now();
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        s.write_all(b"GET /api/snapshot HTTP/1.1\r\n").unwrap();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).unwrap();
        let elapsed = start.elapsed();

        let text = String::from_utf8(buf).unwrap();
        assert!(
            text.starts_with("HTTP/1.1 408 Request Timeout\r\n"),
            "expected 408 status line, got: {text:?}"
        );
        let (headers, body) = text.split_once("\r\n\r\n").unwrap();
        assert_security_headers(headers);
        assert!(headers.to_ascii_lowercase().contains("connection: close"));
        let err_val: Value = serde_json::from_str(body).unwrap();
        assert_eq!(err_val["error"], "request_timeout");
        assert!(
            elapsed < Duration::from_millis(1200),
            "stalled 408 exceeded expected total deadline bound: {elapsed:?}"
        );

        // Confirm socket is actually closed (subsequent read returns 0 / EOF).
        let mut tail = [0u8; 8];
        assert_eq!(s.read(&mut tail).unwrap(), 0);
    }

    // 3. Slowly fragmented incomplete headers MUST NOT extend the 600ms absolute deadline.
    //    Send 5 fragments across ~360ms (0, 90, 180, 270, 360ms); if the server mistakenly
    //    reset its timeout on each arriving chunk it would wait until >=810ms, whereas the
    //    absolute deadline fires around ~450-500ms (< 750ms).
    let frag_start = Instant::now();
    let mut frag_stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    frag_stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let chunks: [&[u8]; 5] = [
        b"GET / ",
        b"HTTP/1.1\r\n",
        b"Host: 127.0.0.1:12345\r\n",
        b"X-Frag-1: a\r\n",
        b"X-Frag-2: b\r\n",
    ];
    for (idx, chunk) in chunks.iter().enumerate() {
        if idx > 0 {
            thread::sleep(Duration::from_millis(90));
        }
        if frag_stream.write_all(chunk).is_err() {
            break;
        }
        let _ = frag_stream.flush();
    }

    let mut frag_buf = Vec::new();
    frag_stream.read_to_end(&mut frag_buf).unwrap();
    let frag_elapsed = frag_start.elapsed();

    let frag_text = String::from_utf8(frag_buf).unwrap();
    assert!(
        frag_text.starts_with("HTTP/1.1 408 Request Timeout\r\n"),
        "fragmented slowloris must still receive 408, got: {frag_text:?}"
    );
    assert!(
        frag_elapsed < Duration::from_millis(750),
        "slow fragments must not extend absolute request deadline: {frag_elapsed:?}"
    );
    let mut eof_probe = [0u8; 4];
    assert_eq!(frag_stream.read(&mut eof_probe).unwrap(), 0);

    // 4. Fast multi-chunk valid GET completes normally with 200 OK.
    let mut split_valid = TcpStream::connect(("127.0.0.1", port)).unwrap();
    split_valid
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    split_valid.write_all(b"GET /api/snapshot ").unwrap();
    thread::sleep(Duration::from_millis(20));
    split_valid
        .write_all(format!("HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n").as_bytes())
        .unwrap();
    thread::sleep(Duration::from_millis(20));
    split_valid.write_all(b"Connection: close\r\n\r\n").unwrap();
    let mut valid_buf = Vec::new();
    split_valid.read_to_end(&mut valid_buf).unwrap();
    let valid_text = String::from_utf8(valid_buf).unwrap();
    assert!(valid_text.starts_with("HTTP/1.1 200 OK\r\n"));

    // 5. Normal GET still succeeds after repeated 408s.
    let ok_after = valid_get(port, "/");
    assert_eq!(ok_after.status, 200);

    server.shutdown();
    server.join();

    // 6. 408 timeout requests must NOT extend server initial_connect_timeout.
    let timeout_srv = MonitorWebServer::bind(
        MonitorStoreMode::Explicit(store),
        MonitorServerConfig {
            initial_connect_timeout: Duration::from_millis(350),
            idle_timeout: Duration::from_secs(10),
            request_deadline: Duration::from_millis(250),
            ..MonitorServerConfig::default()
        },
    )
    .unwrap()
    .spawn()
    .unwrap();
    let t_port = timeout_srv.port();
    let t_start = Instant::now();
    let mut stalled = TcpStream::connect(("127.0.0.1", t_port)).unwrap();
    stalled
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stalled.write_all(b"GET / HTTP/1.1\r\n").unwrap();
    let mut t_buf = Vec::new();
    stalled.read_to_end(&mut t_buf).unwrap();
    assert!(
        String::from_utf8(t_buf)
            .unwrap()
            .starts_with("HTTP/1.1 408 ")
    );
    timeout_srv.join();
    assert!(
        t_start.elapsed() < Duration::from_secs(2),
        "408 timeout must not extend server lifetime"
    );
}

#[test]
fn r3_single_root_removal_repro_and_html_invalidation_late_response_guards() {
    // 1. Exact reproduction case: single known root with 2 runs -> select -> cache hit ->
    //    remove from manifest -> first request with old token immediately rejected (no old runs) ->
    //    refresh picker shows 0 roots -> re-register recovers selection cleanly.
    let fx = ScopedDir::new("r3-repro");
    let home = fx.path().join("home");
    let store_a = fx.path().join("store-a");
    let bare_cwd = fx.path().join("empty-cwd");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&store_a).unwrap();
    fs::create_dir_all(&bare_cwd).unwrap();

    let _ = seed_run(
        &store_a,
        "repro-run-01",
        "2026-04-01T10:00:00Z",
        SimulationScenario::Correct,
        Some(ResolutionDecision::Accepted),
        true,
    );
    let _ = seed_run(
        &store_a,
        "repro-run-02",
        "2026-04-01T10:05:00Z",
        SimulationScenario::Flawed,
        None,
        false,
    );
    register_known_store_sync(&home, &store_a).unwrap();

    let server = MonitorWebServer::bind(
        MonitorStoreMode::AutoCwd {
            cwd: bare_cwd,
            home_dir: Some(home.clone()),
        },
        MonitorServerConfig {
            cache_ttl: Duration::from_secs(30),
            ..MonitorServerConfig::default()
        },
    )
    .unwrap()
    .spawn()
    .unwrap();
    let port = server.port();

    let list1 = valid_get(port, "/api/snapshot");
    assert_eq!(list1.status, 200);
    let v_list1: Value = serde_json::from_str(&list1.body).unwrap();
    let stores1 = v_list1["known_stores"].as_array().unwrap();
    assert_eq!(stores1.len(), 1);
    let tok_a = stores1[0]["token"].as_str().unwrap().to_string();

    // First select + second select hits cache.
    let sel1 = valid_get(port, &format!("/api/snapshot?store={tok_a}"));
    assert_eq!(sel1.status, 200);
    let v_sel1: Value = serde_json::from_str(&sel1.body).unwrap();
    assert_eq!(v_sel1["snapshot"]["total_runs"], 2);
    assert_eq!(v_sel1["served_from_cache"], false);

    let sel2 = valid_get(port, &format!("/api/snapshot?store={tok_a}"));
    assert_eq!(sel2.status, 200);
    let v_sel2: Value = serde_json::from_str(&sel2.body).unwrap();
    assert_eq!(v_sel2["snapshot"]["total_runs"], 2);
    assert_eq!(v_sel2["served_from_cache"], true);
    assert_eq!(server.scan_count(), 1);

    // Test fixture removes store_a from known_stores.json (now 0 stores).
    let reg_path = pairtern::monitor_stores::known_stores_path(&home);
    fs::write(
        &reg_path,
        serde_json::to_vec_pretty(&json!({
            "schema": pairtern::monitor_stores::KNOWN_STORES_SCHEMA,
            "stores": []
        }))
        .unwrap(),
    )
    .unwrap();

    // FIRST request with old token MUST be rejected immediately without returning cached runs.
    let stale_resp = valid_get(port, &format!("/api/snapshot?store={tok_a}"));
    assert_eq!(stale_resp.status, 403);
    assert_security_headers(&stale_resp.headers);
    let stale_val: Value = serde_json::from_str(&stale_resp.body).unwrap();
    assert_eq!(stale_val["error"], "store_selection_invalid");
    assert!(!stale_resp.body.contains("repro-run-01"));
    assert!(!stale_resp.body.contains("repro-run-02"));

    // Picker refresh confirms 0 known stores and safe empty/selection state.
    let list2 = valid_get(port, "/api/snapshot");
    assert_eq!(list2.status, 200);
    let v_list2: Value = serde_json::from_str(&list2.body).unwrap();
    assert_eq!(v_list2["selection_required"], true);
    assert!(v_list2["snapshot"].is_null());
    assert_eq!(v_list2["known_stores"].as_array().unwrap().len(), 0);

    // Re-registering store_a allows recovery selection with fresh scan (old cache was purged).
    register_known_store_sync(&home, &store_a).unwrap();
    let list3 = valid_get(port, "/api/snapshot");
    assert_eq!(list3.status, 200);
    let v_list3: Value = serde_json::from_str(&list3.body).unwrap();
    let tok_a_rec = v_list3["known_stores"][0]["token"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(tok_a_rec, tok_a);

    let rec_sel = valid_get(port, &format!("/api/snapshot?store={tok_a_rec}"));
    assert_eq!(rec_sel.status, 200);
    let v_rec: Value = serde_json::from_str(&rec_sel.body).unwrap();
    assert_eq!(v_rec["snapshot"]["total_runs"], 2);
    assert_eq!(v_rec["served_from_cache"], false);
    assert_eq!(server.scan_count(), 2);

    server.shutdown();
    server.join();

    // 2. Frontend HTML invariants: invalidation clears old tasks/token, shows Chinese guidance,
    //    guards against late async responses & retry loops, and preserves strict CSP/safe DOM.
    assert!(MONITOR_HTML.contains("store_selection_invalid"));
    assert!(MONITOR_HTML.contains("handleStoreSelectionInvalidated"));
    assert!(MONITOR_HTML.contains("clearWorkspaceDom"));
    assert!(MONITOR_HTML.contains("存储根选择已失效"));
    assert!(MONITOR_HTML.contains("seq !== state.requestSeq"));
    assert!(MONITOR_HTML.contains("recoveryInProgress"));
    assert!(MONITOR_HTML.contains("AbortController"));
    let csp = monitor_csp_header();
    assert!(csp.contains("default-src 'none'"));
    assert!(!csp.contains("unsafe-inline"));
}

#[test]
fn v2_csp_hash_normalizes_lf_crlf_and_lone_cr_and_matches_live_index_response() {
    // Independent precomputed SHA-256 Base64 digests of canonical LF inputs (not derived via production code).
    const EXPECTED_SCRIPT_LF_HASH: &str = "prkAbhv2AiipsLjsPLhBqK3VRnVV1sOH8rPmdLfPiOY=";
    const EXPECTED_STYLE_LF_HASH: &str = "Kxz4FHnhPaLGZzRAuo/c56J+0SsfRP2lAt6iwlsnnTE=";
    const RAW_UNNORMALIZED_SCRIPT_CRLF_HASH: &str = "DxaeZoF6Lnar6HT4DU3tl/34w0Y/6tMioHdvBUw0TW4=";
    const RAW_UNNORMALIZED_STYLE_CRLF_HASH: &str = "fQ0+E+uokPpjvQZI0k05XnvdoSKlE47PhDHJDZ7j8rI=";
    const EXPECTED_MIXED_LF_HASH: &str = "a2P34U+iFmjDxau9WPQiAJ45z9el4XealNg63dhmtC4=";

    let html_lf = "<html><head><style>\nbody { color: #111; }\n.ok { display: block; }\n</style></head><body><script>\nconst msg = 1;\nconsole.log(msg);\n</script></body></html>";
    let html_crlf = "<html><head><style>\r\nbody { color: #111; }\r\n.ok { display: block; }\r\n</style></head><body><script>\r\nconst msg = 1;\r\nconsole.log(msg);\r\n</script></body></html>";
    let html_cr = "<html><head><style>\rbody { color: #111; }\r.ok { display: block; }\r</style></head><body><script>\rconst msg = 1;\rconsole.log(msg);\r</script></body></html>";
    let html_mixed = "<style>\r\nline1\r\r\nline2\rline3\r</style><script>\r\nline1\r\r\nline2\rline3\r</script>";

    for (label, doc) in [("LF", html_lf), ("CRLF", html_crlf), ("CR", html_cr)] {
        let script_hash =
            extract_tag_sha256_base64(doc, "<script>", "</script>").expect("script hash extracted");
        let style_hash =
            extract_tag_sha256_base64(doc, "<style>", "</style>").expect("style hash extracted");
        assert_eq!(
            script_hash, EXPECTED_SCRIPT_LF_HASH,
            "{label} <script> hash must equal canonical LF SHA-256"
        );
        assert_ne!(
            script_hash, RAW_UNNORMALIZED_SCRIPT_CRLF_HASH,
            "{label} <script> hash must not hash raw CRLF bytes"
        );
        assert_eq!(
            style_hash, EXPECTED_STYLE_LF_HASH,
            "{label} <style> hash must equal canonical LF SHA-256"
        );
        assert_ne!(
            style_hash, RAW_UNNORMALIZED_STYLE_CRLF_HASH,
            "{label} <style> hash must not hash raw CRLF bytes"
        );
    }

    assert_eq!(
        extract_tag_sha256_base64(html_mixed, "<script>", "</script>").as_deref(),
        Some(EXPECTED_MIXED_LF_HASH)
    );
    assert_eq!(
        extract_tag_sha256_base64(html_mixed, "<style>", "</style>").as_deref(),
        Some(EXPECTED_MIXED_LF_HASH)
    );

    // Duplicate script/style blocks must still be rejected.
    let dup_script = "<script>a</script><script>b</script>";
    let dup_style = "<style>a</style><style>b</style>";
    assert!(extract_tag_sha256_base64(dup_script, "<script>", "</script>").is_none());
    assert!(extract_tag_sha256_base64(dup_style, "<style>", "</style>").is_none());

    // Simulate LF, CRLF, and lone-CR checkouts of real embedded MONITOR_HTML in memory.
    let monitor_lf = MONITOR_HTML.replace("\r\n", "\n").replace('\r', "\n");
    let monitor_crlf = monitor_lf.replace('\n', "\r\n");
    let monitor_cr = monitor_lf.replace('\n', "\r");

    let expected_monitor_script = independent_lf_hash_for_tag(&monitor_lf, "<script>", "</script>");
    let expected_monitor_style = independent_lf_hash_for_tag(&monitor_lf, "<style>", "</style>");

    for (variant, html_variant) in [
        ("LF", monitor_lf.as_str()),
        ("CRLF", monitor_crlf.as_str()),
        ("CR", monitor_cr.as_str()),
    ] {
        assert_eq!(
            extract_tag_sha256_base64(html_variant, "<script>", "</script>").as_deref(),
            Some(expected_monitor_script.as_str()),
            "MONITOR_HTML {variant} script hash mismatch"
        );
        assert_eq!(
            extract_tag_sha256_base64(html_variant, "<style>", "</style>").as_deref(),
            Some(expected_monitor_style.as_str()),
            "MONITOR_HTML {variant} style hash mismatch"
        );
    }

    // Verify real GET / response body and Content-Security-Policy header on a live loopback server.
    let fx = ScopedDir::new("v2-csp-live");
    let store = fx.path().join("store");
    fs::create_dir_all(&store).unwrap();
    let server = MonitorWebServer::bind(
        MonitorStoreMode::Explicit(store),
        MonitorServerConfig::default(),
    )
    .unwrap()
    .spawn()
    .unwrap();

    let resp = valid_get(server.port(), "/");
    assert_eq!(resp.status, 200);
    assert_security_headers(&resp.headers);
    assert_eq!(resp.body, MONITOR_HTML);

    let live_csp = extract_header_value(&resp.headers, "content-security-policy")
        .expect("live GET / must include Content-Security-Policy header");
    let expected_csp = format!(
        "default-src 'none'; connect-src 'self'; script-src 'sha256-{expected_monitor_script}'; style-src 'sha256-{expected_monitor_style}'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'; object-src 'none'"
    );
    assert_eq!(live_csp, expected_csp);
    assert_eq!(monitor_csp_header(), expected_csp);

    server.shutdown();
    server.join();
}

fn web_tree_digest_snapshot(root: &Path) -> std::collections::BTreeMap<String, String> {
    fn walk(base: &Path, dir: &Path, out: &mut std::collections::BTreeMap<String, String>) {
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() && !meta.file_type().is_symlink() {
                out.insert(rel, "dir".to_string());
                walk(base, &path, out);
            } else if meta.is_file() && !meta.file_type().is_symlink() {
                let bytes = fs::read(&path).unwrap();
                out.insert(rel, compute_sha256_digest(&bytes).as_str().to_string());
            } else {
                out.insert(rel, "special".to_string());
            }
        }
    }
    let mut map = std::collections::BTreeMap::new();
    walk(root, root, &mut map);
    map
}

fn seed_web_worktree_run(
    store: &Path,
    run_id_str: &str,
    created_at: &str,
    file_count: usize,
    decision: Option<ResolutionDecision>,
    with_ack: bool,
) -> (RunRecord, DeliveryRecord, Option<ResolutionRecord>) {
    use pairtern::development::{Submission, TASK};
    use pairtern::execution::StreamMetadataCounts;
    use pairtern::native::MODEL;
    use pairtern::native::worktree::{
        CHECK_UTF8_NONEMPTY_NO_NUL, ChangedFileSummary, CheckSummary, WORKTREE_SUMMARY_SCHEMA_V2,
        WorktreeDeliverySummary,
    };
    use pairtern::observation::extract_native_observation;
    use pairtern::{ArtifactPayload, DeliveryArtifact, DeliveryOutcome};

    let run_id = RunId::new(run_id_str).unwrap();
    let run_dir = store
        .join(STORE_DIR_NAME)
        .join(RUNS_DIR_NAME)
        .join(run_id.as_str());
    fs::create_dir_all(&run_dir).unwrap();
    let ts = Timestamp::new(created_at).unwrap();
    let raw_prompt = "WEB_RAW_PROMPT_SECRET_9911";
    let run = RunRecord {
        version: PROTOCOL_VERSION,
        run_id: run_id.clone(),
        task_id: TaskId::new(TASK).unwrap(),
        origin_thread_id: ThreadId::new(ORIGIN_UUID).unwrap(),
        input_digest: compute_sha256_digest(raw_prompt.as_bytes()),
        created_at: ts.clone(),
    };
    fs::write(
        run_dir.join(RUN_FILE),
        serde_json::to_vec_pretty(&run).unwrap(),
    )
    .unwrap();

    let mut changes = Vec::with_capacity(file_count);
    let mut allowed = Vec::with_capacity(file_count);
    for idx in 0..file_count {
        let path = format!("src/web_f{idx:03}.rs");
        allowed.push(path.clone());
        changes.push(ChangedFileSummary {
            path,
            kind: if idx % 2 == 0 {
                "added".to_string()
            } else {
                "modified".to_string()
            },
            before_sha256: None,
            after_sha256: "sha256:2222222222222222222222222222222222222222222222222222222222222222"
                .to_string(),
        });
    }
    let ndjson = json!({
        "event": "result",
        "conversation_id": "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
        "result": {
            "conversation_id": "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
            "status": "SUCCESS",
            "response": "WEB_RAW_ANSWER_SECRET_8822",
            "finished_reason": "stop"
        }
    })
    .to_string();
    let obs = extract_native_observation(&ndjson, StreamMetadataCounts::default(), 0);
    let wt_summary = WorktreeDeliverySummary {
        schema: WORKTREE_SUMMARY_SCHEMA_V2.to_string(),
        worktree: r"D:\private\web-secret-worktree".to_string(),
        session: "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".to_string(),
        model: MODEL.to_string(),
        baseline_digest: "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            .to_string(),
        after_digest: "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            .to_string(),
        head_oid: None,
        allowed: allowed.clone(),
        changes,
        checks: vec![CheckSummary {
            name: CHECK_UTF8_NONEMPTY_NO_NUL.to_string(),
            exit_code: 0,
            passed: true,
        }],
        note: "WEB_RAW_NOTE_SECRET_7733".to_string(),
        native_observation: obs,
    };

    let msg = MessageId::new("msg-web-wt-1").unwrap();
    let art = DeliveryArtifact {
        version: PROTOCOL_VERSION,
        run_id: run.run_id.clone(),
        task_id: run.task_id.clone(),
        origin_thread_id: run.origin_thread_id.clone(),
        message_id: msg.clone(),
        input_digest: run.input_digest.clone(),
        outcome: DeliveryOutcome::Success,
        scenario_label: "development".to_string(),
        produced_at: ts.clone(),
        payload: ArtifactPayload::Development(Submission {
            prompt: raw_prompt.to_string(),
            proposal: Some(Proposal {
                text: serde_json::to_string(&wt_summary).unwrap(),
                model: MODEL.to_string(),
                total_tokens: Some(88),
            }),
            failure: None,
            failure_details: None,
        }),
    };
    let art_dir = store
        .join(STORE_DIR_NAME)
        .join(ARTIFACTS_DIR_NAME)
        .join(run.run_id.as_str());
    fs::create_dir_all(&art_dir).unwrap();
    let mut art_bytes = serde_json::to_vec_pretty(&art).unwrap();
    art_bytes.push(b'\n');
    let payload_digest = compute_sha256_digest(&art_bytes);
    fs::write(art_dir.join(ARTIFACT_FILE), art_bytes).unwrap();

    let del = DeliveryRecord {
        version: PROTOCOL_VERSION,
        run_id: run.run_id.clone(),
        task_id: run.task_id.clone(),
        origin_thread_id: run.origin_thread_id.clone(),
        input_digest: run.input_digest.clone(),
        message_id: msg,
        outcome: DeliveryOutcome::Success,
        payload_digest,
        delivered_at: Timestamp::new("2026-04-01T10:05:00Z").unwrap(),
    };
    fs::write(
        run_dir.join(DELIVERY_FILE),
        serde_json::to_vec_pretty(&del).unwrap(),
    )
    .unwrap();

    let meta = MonitorMeta::new(
        run.run_id.clone(),
        "worktree",
        MonitorActor::sanitized("codex", "Codex", Some("gpt-5")),
        MonitorActor::sanitized("gemini", "Gemini", Some(MODEL)),
        Some("wt-web".to_string()),
        Some(&allowed),
        Some(900),
        ts,
    )
    .with_task_metadata(
        Some("TASK-043-WEB".to_string()),
        Some("Web 详情接口回归".to_string()),
    );
    write_monitor_meta_once(store, &meta).unwrap();

    let res = decision.map(|dec| {
        let claim = ClaimRecord {
            version: PROTOCOL_VERSION,
            run_id: del.run_id.clone(),
            task_id: del.task_id.clone(),
            origin_thread_id: del.origin_thread_id.clone(),
            message_id: del.message_id.clone(),
            delivery_outcome: del.outcome,
            payload_digest: del.payload_digest.clone(),
            claimed_at: Timestamp::new("2026-04-01T10:06:00Z").unwrap(),
        };
        fs::write(
            run_dir.join(CLAIM_FILE),
            serde_json::to_vec_pretty(&claim).unwrap(),
        )
        .unwrap();
        let r = ResolutionRecord {
            version: PROTOCOL_VERSION,
            run_id: del.run_id.clone(),
            task_id: del.task_id.clone(),
            origin_thread_id: del.origin_thread_id.clone(),
            message_id: del.message_id.clone(),
            delivery_outcome: del.outcome,
            payload_digest: del.payload_digest.clone(),
            decision: dec,
            reason: NonEmptyText::new("WEB_RAW_REVIEW_REASON_SECRET_6644").unwrap(),
            evidence: NonEmptyText::new("WEB_RAW_REVIEW_EVIDENCE_SECRET_5533").unwrap(),
            resolved_at: Timestamp::new("2026-04-01T10:07:00Z").unwrap(),
        };
        fs::write(
            run_dir.join(RESOLUTION_FILE),
            serde_json::to_vec_pretty(&r).unwrap(),
        )
        .unwrap();
        if with_ack {
            let ack = AckRecord {
                version: PROTOCOL_VERSION,
                run_id: r.run_id.clone(),
                task_id: r.task_id.clone(),
                origin_thread_id: r.origin_thread_id.clone(),
                message_id: r.message_id.clone(),
                payload_digest: r.payload_digest.clone(),
                resolution_decision: r.decision,
                resolved_at: r.resolved_at.clone(),
                acknowledged_at: Timestamp::new("2026-04-01T10:08:00Z").unwrap(),
            };
            fs::write(
                run_dir.join(ACK_FILE),
                serde_json::to_vec_pretty(&ack).unwrap(),
            )
            .unwrap();
        }
        r
    });
    (run, del, res)
}

#[test]
fn m38c_web_api_detail_endpoints_display_copy_fallback_no_leak_and_size_bounds() {
    use pairtern::monitor::{
        MAX_DETAIL_FILES, MAX_DETAIL_RESPONSE_BYTES, MAX_MONITOR_DISPLAY_TEXT_BYTES,
        MONITOR_DETAIL_SCHEMA, MONITOR_DISPLAY_AUTHORITY, MONITOR_DISPLAY_SCHEMA,
        MonitorDisplayKind,
    };
    use pairtern::monitor_storage::monitor_display_path;

    let fx = ScopedDir::new("m38c-web-detail");
    let store = fx.path().join("store");
    fs::create_dir_all(&store).unwrap();

    // Seed 52 completed runs + 1 active worktree run so snapshot limit (50) hides oldest completed runs.
    let (wt_run, _wt_del, wt_res) = seed_web_worktree_run(
        &store,
        "web-det-main-01",
        "2026-04-01T12:00:00Z",
        MAX_DETAIL_FILES + 4,
        Some(ResolutionDecision::Accepted),
        true,
    );
    let wt_res = wt_res.unwrap();
    for i in 0..52usize {
        let ts = format!("2026-04-01T08:{:02}:00Z", i);
        let _ = seed_run(
            &store,
            &format!("web-det-hist-{i:02}"),
            &ts,
            SimulationScenario::Correct,
            Some(ResolutionDecision::Accepted),
            true,
        );
    }

    // Prepare max-size safe display_task.json (12 KiB) & valid display_review.json.
    let run_sha = compute_sha256_digest(
        &fs::read(
            store
                .join(STORE_DIR_NAME)
                .join(RUNS_DIR_NAME)
                .join(wt_run.run_id.as_str())
                .join(RUN_FILE),
        )
        .unwrap(),
    );
    let res_sha = compute_sha256_digest(
        &fs::read(
            store
                .join(STORE_DIR_NAME)
                .join(RUNS_DIR_NAME)
                .join(wt_run.run_id.as_str())
                .join(RESOLUTION_FILE),
        )
        .unwrap(),
    );
    let big_safe_text = "安全展示行：TASK-043 只读详情测试。\n".repeat(199);
    assert!(big_safe_text.len() <= MAX_MONITOR_DISPLAY_TEXT_BYTES);
    let task_disp_path = monitor_display_path(&store, &wt_run.run_id, MonitorDisplayKind::Task);
    fs::create_dir_all(task_disp_path.parent().unwrap()).unwrap();
    fs::write(
        &task_disp_path,
        serde_json::to_vec(&json!({
            "schema": MONITOR_DISPLAY_SCHEMA,
            "run_id": wt_run.run_id.as_str(),
            "kind": "task",
            "authority": MONITOR_DISPLAY_AUTHORITY,
            "prepared_by": "Codex",
            "prepared_at": "2026-04-01T12:00:05Z",
            "binding": {
                "record_file": RUN_FILE,
                "record_sha256": run_sha.as_str(),
                "task_id": wt_run.task_id.as_str(),
                "input_digest": wt_run.input_digest.as_str()
            },
            "text": big_safe_text
        }))
        .unwrap(),
    )
    .unwrap();

    let rev_disp_path = monitor_display_path(&store, &wt_run.run_id, MonitorDisplayKind::Review);
    fs::write(
        &rev_disp_path,
        serde_json::to_vec(&json!({
            "schema": MONITOR_DISPLAY_SCHEMA,
            "run_id": wt_run.run_id.as_str(),
            "kind": "review",
            "authority": MONITOR_DISPLAY_AUTHORITY,
            "prepared_by": "Codex",
            "prepared_at": "2026-04-01T10:07:10Z",
            "binding": {
                "record_file": RESOLUTION_FILE,
                "record_sha256": res_sha.as_str(),
                "task_id": wt_res.task_id.as_str(),
                "input_digest": wt_run.input_digest.as_str(),
                "message_id": wt_res.message_id.as_str(),
                "payload_digest": wt_res.payload_digest.as_str(),
                "delivery_outcome": "success",
                "resolution_decision": "accepted"
            },
            "text": "复核正文展示：独立复核通过，待人工合并。"
        }))
        .unwrap(),
    )
    .unwrap();

    let server = MonitorWebServer::bind(
        MonitorStoreMode::Explicit(store.clone()),
        MonitorServerConfig {
            cache_ttl: Duration::from_secs(30),
            ..MonitorServerConfig::default()
        },
    )
    .unwrap()
    .spawn()
    .unwrap();
    let port = server.port();

    let snap_resp = valid_get(port, "/api/snapshot");
    assert_eq!(snap_resp.status, 200);
    let snap_val: Value = serde_json::from_str(&snap_resp.body).unwrap();
    let tok = snap_val["active_store"]["token"]
        .as_str()
        .unwrap()
        .to_string();

    let before_tree = web_tree_digest_snapshot(&store);

    // 1. Task -> full_text from valid display_task.json, within MAX_DETAIL_RESPONSE_BYTES.
    let r_task = valid_get(
        port,
        &format!("/api/detail?store={tok}&run=web-det-main-01&kind=task"),
    );
    assert_eq!(r_task.status, 200);
    assert_security_headers(&r_task.headers);
    assert!(r_task.body.len() <= MAX_DETAIL_RESPONSE_BYTES);
    let v_task: Value = serde_json::from_str(&r_task.body).unwrap();
    assert_eq!(v_task["ok"], true);
    assert_eq!(v_task["schema"], MONITOR_DETAIL_SCHEMA);
    assert_eq!(v_task["active_store"]["token"], tok);
    assert_eq!(v_task["detail"]["content_type"], "full_text");
    assert_eq!(v_task["detail"]["content_source"], "display_copy");
    assert_eq!(
        v_task["detail"]["content_timestamp"],
        "2026-04-01T12:00:05Z"
    );
    assert_eq!(v_task["detail"]["display_copy"]["state"], "loaded");
    assert_eq!(v_task["detail"]["display_copy"]["non_authoritative"], true);
    assert_eq!(v_task["detail"]["full_text"], big_safe_text);

    // 2. Delivery -> absent display_delivery.json -> summary fallback (no full_text).
    let r_del = valid_get(
        port,
        &format!("/api/detail?store={tok}&run=web-det-main-01&kind=delivery"),
    );
    assert_eq!(r_del.status, 200);
    assert_security_headers(&r_del.headers);
    assert!(r_del.body.len() <= MAX_DETAIL_RESPONSE_BYTES);
    let v_del: Value = serde_json::from_str(&r_del.body).unwrap();
    assert_eq!(v_del["detail"]["content_type"], "summary");
    assert_eq!(v_del["detail"]["content_source"], "verified_artifact");
    assert_eq!(v_del["detail"]["display_copy"]["state"], "absent");
    assert!(v_del["detail"].get("full_text").is_none());
    assert_eq!(
        v_del["detail"]["delivery_summary"]["self_reported_tests_are_not_acceptance"],
        true
    );

    // 3. Files -> verified truncated file manifest, within MAX_DETAIL_RESPONSE_BYTES.
    let r_files = valid_get(
        port,
        &format!("/api/detail?store={tok}&run=web-det-main-01&kind=files"),
    );
    assert_eq!(r_files.status, 200);
    assert_security_headers(&r_files.headers);
    assert!(r_files.body.len() <= MAX_DETAIL_RESPONSE_BYTES);
    let v_files: Value = serde_json::from_str(&r_files.body).unwrap();
    assert_eq!(v_files["detail"]["content_type"], "summary");
    assert_eq!(
        v_files["detail"]["files_summary"]["total_files"],
        MAX_DETAIL_FILES + 4
    );
    assert_eq!(
        v_files["detail"]["files_summary"]["shown_files"],
        MAX_DETAIL_FILES
    );
    assert_eq!(v_files["detail"]["files_summary"]["truncated"], true);
    assert_eq!(v_files["detail"]["files_summary"]["omitted_files"], 4);

    // 4. Review -> full_text from valid display_review.json, never leaks raw reason/evidence/UUID.
    let r_rev = valid_get(
        port,
        &format!("/api/detail?store={tok}&run=web-det-main-01&kind=review"),
    );
    assert_eq!(r_rev.status, 200);
    assert_security_headers(&r_rev.headers);
    let v_rev: Value = serde_json::from_str(&r_rev.body).unwrap();
    assert_eq!(v_rev["detail"]["content_type"], "full_text");
    assert_eq!(v_rev["detail"]["content_source"], "display_copy");
    assert_eq!(
        v_rev["detail"]["review_summary"]["resolution_decision"],
        "accepted"
    );
    assert_eq!(
        v_rev["detail"]["review_summary"]["not_merged_by_default"],
        true
    );

    for body in [&r_task.body, &r_del.body, &r_files.body, &r_rev.body] {
        for canary in [
            "WEB_RAW_PROMPT_SECRET_9911",
            "WEB_RAW_ANSWER_SECRET_8822",
            "WEB_RAW_NOTE_SECRET_7733",
            "WEB_RAW_REVIEW_REASON_SECRET_6644",
            "WEB_RAW_REVIEW_EVIDENCE_SECRET_5533",
            "web-secret-worktree",
            ORIGIN_UUID,
        ] {
            assert!(!body.contains(canary), "detail leaked {canary}");
        }
    }

    // 5. Snapshot visibility boundary: oldest omitted run beyond 50 MUST return 404.
    let r_omitted = valid_get(
        port,
        &format!("/api/detail?store={tok}&run=web-det-hist-00&kind=task"),
    );
    assert_eq!(r_omitted.status, 404);
    assert_security_headers(&r_omitted.headers);
    assert!(!r_omitted.body.contains("web-det-hist-00"));

    // Read-only guarantee before tampering test.
    assert_eq!(web_tree_digest_snapshot(&store), before_tree);

    // 6. No stale response reuse: tampering display_task.json on disk immediately falls back even with 30s cache_ttl!
    fs::write(&task_disp_path, b"{\"tampered\":true}").unwrap();
    let r_task_tampered = valid_get(
        port,
        &format!("/api/detail?store={tok}&run=web-det-main-01&kind=task"),
    );
    assert_eq!(r_task_tampered.status, 200);
    let v_tt: Value = serde_json::from_str(&r_task_tampered.body).unwrap();
    assert_eq!(v_tt["detail"]["content_type"], "summary");
    assert_eq!(v_tt["detail"]["display_copy"]["state"], "fallback_invalid");
    assert!(v_tt["detail"].get("full_text").is_none());

    server.shutdown();
    server.join();
}

#[test]
fn m38c_web_api_detail_security_matrix_and_no_lifetime_extension() {
    let fx = ScopedDir::new("m38c-web-det-sec");
    let store = fx.path().join("store");
    fs::create_dir_all(&store).unwrap();
    let _ = seed_run(
        &store,
        "web-det-sec-01",
        "2026-04-01T10:00:00Z",
        SimulationScenario::Correct,
        Some(ResolutionDecision::Accepted),
        true,
    );

    let server = MonitorWebServer::bind(
        MonitorStoreMode::Explicit(store.clone()),
        MonitorServerConfig::default(),
    )
    .unwrap()
    .spawn()
    .unwrap();
    let port = server.port();

    let snap = valid_get(port, "/api/snapshot");
    let tok = serde_json::from_str::<Value>(&snap.body).unwrap()["active_store"]["token"]
        .as_str()
        .unwrap()
        .to_string();

    // Query parameter rejection matrix.
    let bad_400 = [
        "/api/detail".to_string(),
        "/api/detail?".to_string(),
        "/api/detail?run=web-det-sec-01&kind=task".to_string(),
        format!("/api/detail?store={tok}&kind=task"),
        format!("/api/detail?store={tok}&run=web-det-sec-01"),
        format!("/api/detail?store={tok}&store={tok}&run=web-det-sec-01&kind=task"),
        format!("/api/detail?store={tok}&run=web-det-sec-01&run=web-det-sec-01&kind=task"),
        format!("/api/detail?store={tok}&run=web-det-sec-01&kind=task&kind=review"),
        format!("/api/detail?store={tok}&run=web-det-sec-01&kind=task&extra=1"),
        format!("/api/detail?store={tok}&run=web-det-sec-01&kind=prompt"),
        format!("/api/detail?store={tok}&run=../escape&kind=task"),
        format!("/api/detail?store={tok}&run=UPPER-RUN&kind=task"),
        format!("/api/detail?store={tok}&run=con&kind=task"),
        format!("/api/detail?store={tok}&run=run%2Fbad&kind=task"),
    ];
    for target in bad_400 {
        let resp = valid_get(port, &target);
        assert_eq!(resp.status, 400, "expected 400 for {target}");
        assert_security_headers(&resp.headers);
        assert!(!resp.body.contains("web-det-sec-01"));
        assert!(!resp.body.contains(&tok));
    }

    // Invalid/foreign store token -> 403 store_selection_invalid without echoing token/path.
    for bad_store in ["st_0000000000000000", "notatoken", "C:/Windows"] {
        let resp = valid_get(
            port,
            &format!("/api/detail?store={bad_store}&run=web-det-sec-01&kind=task"),
        );
        assert_eq!(resp.status, 403, "expected 403 for store={bad_store}");
        assert_security_headers(&resp.headers);
        assert!(!resp.body.contains(bad_store));
    }

    // Unknown run -> 404.
    let r_404 = valid_get(
        port,
        &format!("/api/detail?store={tok}&run=missing-run-99&kind=task"),
    );
    assert_eq!(r_404.status, 404);
    assert!(!r_404.body.contains("missing-run-99"));

    // Non-GET, Host, Origin, Sec-Fetch-Site, Content-Length, Transfer-Encoding on /api/detail.
    let detail_url = format!("/api/detail?store={tok}&run=web-det-sec-01&kind=task");
    for method in ["POST", "PUT", "DELETE", "HEAD", "OPTIONS"] {
        let resp = send_raw_http(
            port,
            format!("{method} {detail_url} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes(),
        );
        assert_eq!(resp.status, 405, "expected 405 for {method}");
        assert!(resp.headers.contains("Allow: GET"));
    }
    let r_bad_host = send_raw_http(
        port,
        format!("GET {detail_url} HTTP/1.1\r\nHost: localhost:{port}\r\n\r\n").as_bytes(),
    );
    assert_eq!(r_bad_host.status, 403);
    let r_bad_origin = send_raw_http(
        port,
        format!(
            "GET {detail_url} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://evil.example\r\n\r\n"
        )
        .as_bytes(),
    );
    assert_eq!(r_bad_origin.status, 403);
    let r_cross_site = send_raw_http(
        port,
        format!(
            "GET {detail_url} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nSec-Fetch-Site: cross-site\r\n\r\n"
        )
        .as_bytes(),
    );
    assert_eq!(r_cross_site.status, 403);
    let r_cl = send_raw_http(
        port,
        format!(
            "GET {detail_url} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 2\r\n\r\nhi"
        )
        .as_bytes(),
    );
    assert_eq!(r_cl.status, 400);
    let big_hdr = "x".repeat(MAX_REQUEST_HEADER_BYTES + 128);
    let r_431 = send_raw_http(
        port,
        format!("GET {detail_url} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Pad: {big_hdr}\r\n\r\n")
            .as_bytes(),
    );
    assert_eq!(r_431.status, 431);

    server.shutdown();
    server.join();

    // Error requests to /api/detail MUST NOT extend server initial-connect lifetime.
    let short_srv = MonitorWebServer::bind(
        MonitorStoreMode::Explicit(store),
        MonitorServerConfig {
            initial_connect_timeout: Duration::from_millis(250),
            idle_timeout: Duration::from_secs(5),
            ..MonitorServerConfig::default()
        },
    )
    .unwrap()
    .spawn()
    .unwrap();
    let sp = short_srv.port();
    let started = Instant::now();
    for _ in 0..4 {
        let resp = valid_get(
            sp,
            "/api/detail?store=st_0000000000000000&run=web-det-sec-01&kind=task",
        );
        assert_eq!(resp.status, 403);
        thread::sleep(Duration::from_millis(45));
    }
    short_srv.join();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "rejected /api/detail requests must never extend server lifetime"
    );
}

#[test]
fn m38c_compact_dashboard_html_invariants_and_detail_dialog_wiring() {
    // Compact single-screen dashboard structure, 5-stage track, 4 read-only /api/detail entries,
    // accessible modal dialog, local clock, and strict anti-demo / zero-unsafe-DOM invariants.
    for required in [
        "PairTern 本地看板",
        "id=\"taskPicker\"",
        "id=\"stageTrack\"",
        "id=\"clock\"",
        "id=\"timeline\"",
        "id=\"docs\"",
        "id=\"detailDialog\"",
        "id=\"techDetailBtn\"",
        "id=\"allLogBtn\"",
        "/api/detail?store=",
        "查看详情",
        "查看正文",
        "查看摘要",
        "查看清单",
        "暂不可用",
        "非权威展示正文",
        "只读摘要（无展示正文）",
        "已校验变更文件清单",
        "自报测试与完成通知均不等于独立复核验收",
        "默认未合并",
        "派发完成（已提交交付）",
        "执行输出已结束（待核验）",
        "isConnected",
        "detailRequestSeq",
    ] {
        assert!(
            MONITOR_HTML.contains(required),
            "monitor.html missing compact dashboard contract marker '{required}'"
        );
    }

    for forbidden_demo in [
        "模拟数据",
        "演示下一步",
        "仅演示",
        "不连接真实任务",
        "unsafe-inline",
        "gemini-4-neon-high",
        "无显式标题",
        "显式绑定 · ",
        "已交付 · 非验收",
    ] {
        assert!(
            !MONITOR_HTML.contains(forbidden_demo),
            "production monitor.html must not contain prototype/demo or stiff marker '{forbidden_demo}'"
        );
    }

    // Verify GET / serves the exact compact HTML with strict SHA-256 CSP header (no unsafe-inline).
    let fx = ScopedDir::new("m38c-compact-html");
    let store = fx.path().join("store");
    fs::create_dir_all(&store).unwrap();
    let server = MonitorWebServer::bind(
        MonitorStoreMode::Explicit(store),
        MonitorServerConfig::default(),
    )
    .unwrap()
    .spawn()
    .unwrap();

    let resp = valid_get(server.port(), "/");
    assert_eq!(resp.status, 200);
    assert_security_headers(&resp.headers);
    assert!(resp.body.contains("id=\"detailDialog\""));
    assert!(resp.body.contains("/api/detail?store="));
    let csp = extract_header_value(&resp.headers, "content-security-policy")
        .expect("CSP header present on GET /");
    assert!(!csp.contains("unsafe-inline"));
    assert!(!csp.contains("unsafe-eval"));

    server.shutdown();
    server.join();
}
