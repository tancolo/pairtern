#![cfg(windows)]
#![forbid(unsafe_code)]

use std::fs;
use std::io::{self, Cursor, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use pairtern::execution::CapturedTurn;
use pairtern::monitor::{
    LivenessState, MonitorActor, MonitorAggregator, MonitorEventKind, MonitorLive, MonitorMeta,
    MonitorStage,
};
use pairtern::monitor_storage::{
    MonitorSession, MonitorSessionConfig, MonitorSessionHooks, monitor_alive_lock_path,
    probe_alive_lock,
};
use pairtern::native::{
    LIVE_MAX_LINE_BYTES, MODEL, STDERR_BYTE_LIMIT, STDOUT_BYTE_LIMIT, drain_stream_incremental,
    parse_agy_live_event,
};
use pairtern::observation::extract_native_observation;
use pairtern::protocol::{RunId, Timestamp};
use serde_json::json;

const SESSION: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";

static SEQ: AtomicU64 = AtomicU64::new(1);

struct ScopedDir(PathBuf);

impl ScopedDir {
    fn new(label: &str) -> Self {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..512 {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("pairtern-mon-stream-{label}-{pid}-{n}"));
            if fs::create_dir(&dir).is_ok() {
                return Self(dir);
            }
        }
        panic!("failed to create temp dir");
    }
}

impl Drop for ScopedDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Gate {
    open: Mutex<bool>,
    cv: Condvar,
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            open: Mutex::new(false),
            cv: Condvar::new(),
        })
    }

    fn open(&self) {
        let mut g = self.open.lock().unwrap();
        *g = true;
        self.cv.notify_all();
    }

    fn wait(&self) {
        let mut g = self.open.lock().unwrap();
        while !*g {
            g = self.cv.wait(g).unwrap();
        }
    }

    fn wait_timeout(&self, timeout: Duration) -> bool {
        let mut g = self.open.lock().unwrap();
        let deadline = Instant::now() + timeout;
        while !*g {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return *g;
            }
            let (next, _) = self.cv.wait_timeout(g, rem).unwrap();
            g = next;
        }
        true
    }
}

struct ChunkedReader<'a> {
    data: &'a [u8],
    pos: usize,
    chunk_sizes: &'a [usize],
    chunk_idx: usize,
    fail_after_bytes: Option<usize>,
}

impl<'a> ChunkedReader<'a> {
    fn new(data: &'a [u8], chunk_sizes: &'a [usize]) -> Self {
        Self {
            data,
            pos: 0,
            chunk_sizes,
            chunk_idx: 0,
            fail_after_bytes: None,
        }
    }

    fn fail_after(mut self, limit: usize) -> Self {
        self.fail_after_bytes = Some(limit);
        self
    }
}

impl Read for ChunkedReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(fail_at) = self.fail_after_bytes
            && self.pos >= fail_at
        {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "injected read error",
            ));
        }
        if self.pos >= self.data.len() {
            return Ok(0);
        }
        let wanted = self.chunk_sizes[self.chunk_idx % self.chunk_sizes.len()].max(1);
        self.chunk_idx += 1;
        let max_len = match self.fail_after_bytes {
            Some(fail_at) => wanted.min(fail_at - self.pos),
            None => wanted,
        };
        let n = max_len.min(buf.len()).min(self.data.len() - self.pos);
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

fn sample_agy_stream(cwd: &str) -> String {
    [
        json!({
            "event": "init",
            "conversation_id": SESSION,
            "init": {
                "model": MODEL,
                "permission_mode": "request-review",
                "cwd": cwd
            }
        })
        .to_string(),
        json!({
            "event": "step_update",
            "conversation_id": SESSION,
            "step_update": {
                "conversation_id": SESSION,
                "step_index": 1,
                "step_type": "tool",
                "state": "ACTIVE",
                "tool_name": "read_file",
                "call_id": "c-1",
                "tool_info": { "name": "read_file", "parameters": { "Path": "src/lib.rs" } }
            }
        })
        .to_string(),
        json!({
            "event": "step_update",
            "conversation_id": SESSION,
            "step_update": {
                "conversation_id": SESSION,
                "step_index": 1,
                "step_type": "tool",
                "state": "DONE",
                "tool_name": "read_file",
                "call_id": "c-1",
                "tool_info": { "name": "read_file", "parameters": { "Path": "src/lib.rs" } }
            }
        })
        .to_string(),
        json!({
            "event": "step_update",
            "conversation_id": SESSION,
            "step_update": {
                "conversation_id": SESSION,
                "step_index": 2,
                "step_type": "tool",
                "state": "ACTIVE",
                "tool_name": "write_file",
                "call_id": "c-2",
                "tool_info": { "name": "write_file", "parameters": { "Path": r"D:\secret-wt\src\lib.rs" } }
            }
        })
        .to_string(),
        json!({
            "event": "step_update",
            "conversation_id": SESSION,
            "step_update": {
                "conversation_id": SESSION,
                "step_index": 2,
                "step_type": "tool",
                "state": "DONE",
                "tool_name": "write_file",
                "call_id": "c-2",
                "tool_info": { "name": "write_file", "parameters": { "Path": r"D:\secret-wt\src\lib.rs" } }
            }
        })
        .to_string(),
        json!({
            "event": "step_update",
            "conversation_id": SESSION,
            "step_update": {
                "conversation_id": SESSION,
                "step_index": 3,
                "step_type": "tool",
                "state": "ACTIVE",
                "tool_name": "run_command",
                "call_id": "c-3",
                "tool_info": { "name": "run_command", "parameters": { "CommandLine": "cargo test --secret-flag" } }
            }
        })
        .to_string(),
        json!({
            "event": "step_update",
            "conversation_id": SESSION,
            "step_update": {
                "conversation_id": SESSION,
                "step_index": 3,
                "step_type": "tool",
                "state": "DONE",
                "tool_name": "run_command",
                "call_id": "c-3",
                "tool_info": {
                    "name": "run_command",
                    "parameters": { "CommandLine": "cargo test --secret-flag" },
                    "output": "Command exited with code 0\nCommand output:\nall good\n"
                }
            }
        })
        .to_string(),
        json!({
            "event": "metadata",
            "conversation_id": SESSION,
            "metadata": { "latency_ms": 12 }
        })
        .to_string(),
        json!({
            "event": "result",
            "conversation_id": SESSION,
            "result": {
                "conversation_id": SESSION,
                "status": "SUCCESS",
                "response": "Completed edits",
                "finished_reason": "stop"
            }
        })
        .to_string(),
    ]
    .join("\n")
        + "\n"
}

fn make_test_meta(name: &str) -> MonitorMeta {
    MonitorMeta::new(
        RunId::new(name).unwrap(),
        "worktree",
        MonitorActor::sanitized("codex", "Codex", None),
        MonitorActor::sanitized("gemini", "Gemini", Some(MODEL)),
        Some("wt".to_string()),
        Some(&["src/lib.rs".to_string()]),
        Some(120),
        Timestamp::new("2026-04-01T10:00:00Z").unwrap(),
    )
}

#[test]
fn p1_04_identical_raw_bytes_formal_validation_active_done_merge_unknown_degrade() {
    let dir = ScopedDir::new("p1-04");
    let cwd = r"D:\wt";
    let ndjson = sample_agy_stream(cwd);

    // Without monitor sink vs with monitor sink -> raw bytes & formal validation 100% identical.
    let raw_plain =
        drain_stream_incremental(Cursor::new(ndjson.as_bytes()), STDOUT_BYTE_LIMIT, None).unwrap();

    let published = Arc::new(Mutex::new(Vec::<MonitorLive>::new()));
    let pub_clone = Arc::clone(&published);
    let active = Gate::new();
    let active_w = Arc::clone(&active);
    let mut sess = MonitorSession::start_with_hooks(
        &dir.0,
        make_test_meta("stream-p1-04"),
        MonitorSessionConfig {
            queue_capacity: 64,
            throttle_interval: Duration::from_millis(1),
            publisher: Some(Box::new(move |live| {
                pub_clone.lock().unwrap().push(live.clone());
                Ok(())
            })),
            line_parser: Some(parse_agy_live_event),
        },
        MonitorSessionHooks {
            on_active: Some(Box::new(move || active_w.open())),
            ..MonitorSessionHooks::default()
        },
    )
    .unwrap();
    let done = sess.completion_handle();
    assert!(active.wait_timeout(Duration::from_secs(5)));
    sess.advance_stage(MonitorStage::Executing);
    let sink = sess.sink();
    let raw_mon = drain_stream_incremental(
        Cursor::new(ndjson.as_bytes()),
        STDOUT_BYTE_LIMIT,
        Some(&sink),
    )
    .unwrap();
    sess.finish(MonitorStage::FinishedSuccess);
    assert!(done.wait_timeout(Duration::from_secs(5)));

    assert_eq!(raw_plain, raw_mon);
    let s1 = String::from_utf8(raw_plain).unwrap();
    let s2 = String::from_utf8(raw_mon).unwrap();
    let t1 = CapturedTurn::parse(MODEL, cwd, &s1).unwrap();
    let t2 = CapturedTurn::parse(MODEL, cwd, &s2).unwrap();
    assert_eq!(t1, t2);
    assert_eq!(
        extract_native_observation(&s1, t1.metadata(), 0),
        extract_native_observation(&s2, t2.metadata(), 0)
    );

    // Verify ACTIVE/DONE merged into 3 steps (not 6!), neutral command summary, no absolute path leak,
    // unknown metadata degraded to heartbeat.
    let last_live = published.lock().unwrap().last().unwrap().clone();
    assert_eq!(last_live.observed_steps, 3);
    assert!(last_live.active_step.is_none());
    let all_summaries: String = last_live
        .recent_events
        .iter()
        .map(|e| e.summary.as_str())
        .collect::<Vec<_>>()
        .join(" | ");
    assert!(!all_summaries.contains("secret-wt"));
    assert!(!all_summaries.contains("secret-flag"));
    assert!(!all_summaries.contains("cargo test"));
    assert!(
        last_live
            .recent_events
            .iter()
            .any(|e| { e.kind == MonitorEventKind::Command && e.exit_code == Some(0) })
    );
    assert!(
        last_live
            .recent_events
            .iter()
            .any(|e| e.kind == MonitorEventKind::Heartbeat)
    );
    assert!(
        last_live
            .recent_events
            .iter()
            .any(|e| e.kind == MonitorEventKind::SessionStarted)
    );

    // Unknown event & unknown tool degrade to Heartbeat; blank line returns None.
    assert!(parse_agy_live_event(b"   \r\n").is_none());
    assert_eq!(
        parse_agy_live_event(br#"{"event":"brand_new_vendor_event"}"#)
            .unwrap()
            .kind,
        MonitorEventKind::Heartbeat
    );
    assert_eq!(
        parse_agy_live_event(b"not-valid-json").unwrap().kind,
        MonitorEventKind::Heartbeat
    );
}

#[test]
fn p1_05_chunking_crlf_cross_chunk_utf8_bad_lines_oversized_no_trailing_nl_io_err() {
    let dir = ScopedDir::new("p1-05");
    let published = Arc::new(Mutex::new(Vec::<MonitorLive>::new()));
    let pub_clone = Arc::clone(&published);
    let active = Gate::new();
    let active_w = Arc::clone(&active);
    let mut sess = MonitorSession::start_with_hooks(
        &dir.0,
        make_test_meta("stream-p1-05"),
        MonitorSessionConfig {
            queue_capacity: 64,
            throttle_interval: Duration::from_millis(1),
            publisher: Some(Box::new(move |live| {
                pub_clone.lock().unwrap().push(live.clone());
                Ok(())
            })),
            line_parser: Some(parse_agy_live_event),
        },
        MonitorSessionHooks {
            on_active: Some(Box::new(move || active_w.open())),
            ..MonitorSessionHooks::default()
        },
    )
    .unwrap();
    let done = sess.completion_handle();
    assert!(active.wait_timeout(Duration::from_secs(5)));
    sess.advance_stage(MonitorStage::Executing);
    let sink = sess.sink();

    // Build payload with:
    // 1) CRLF init line
    // 2) Cross-chunk multibyte UTF-8 line
    // 3) Bad non-UTF-8 line
    // 4) Oversized >64 KiB line (70 KiB)
    // 5) Trailing valid event line WITHOUT trailing newline
    let mut payload = Vec::new();
    payload.extend_from_slice(br#"{"event":"init","init":{}}"#);
    payload.extend_from_slice(b"\r\n");
    payload.extend_from_slice(
        json!({
            "event": "step_update",
            "step_update": {
                "step_index": 1,
                "step_type": "tool",
                "state": "DONE",
                "tool_name": "read_file",
                "tool_info": { "name": "read_file", "parameters": { "Path": "docs/中文说明.md" } }
            }
        })
        .to_string()
        .as_bytes(),
    );
    payload.extend_from_slice(b"\r\n");
    payload.extend_from_slice(&[0xff, 0xfe, b'b', b'a', b'd', b'\n']);
    let huge = format!(
        "{{\"event\":\"metadata\",\"pad\":\"{}\"}}\n",
        "A".repeat(LIVE_MAX_LINE_BYTES + 4096)
    );
    payload.extend_from_slice(huge.as_bytes());
    payload
        .extend_from_slice(br#"{"event":"result","result":{"status":"SUCCESS","response":"ok"}}"#);

    // Odd chunk sizes split multibyte UTF-8 chars AND split \r\n across chunk boundaries!
    let reader = ChunkedReader::new(&payload, &[3, 7, 1, 13, 8192, 5]);
    let raw = drain_stream_incremental(reader, STDOUT_BYTE_LIMIT, Some(&sink)).unwrap();
    sess.finish(MonitorStage::FinishedSuccess);
    assert!(done.wait_timeout(Duration::from_secs(5)));

    // Raw bytes MUST be 100% preserved byte-for-byte including bad UTF-8 and 70 KiB line!
    assert_eq!(raw, payload);

    let last = published.lock().unwrap().last().unwrap().clone();
    assert!(
        last.recent_events
            .iter()
            .any(|e| e.kind == MonitorEventKind::SessionStarted)
    );
    assert!(
        last.recent_events
            .iter()
            .any(|e| e.kind == MonitorEventKind::FileRead && e.summary.contains("中文说明.md"))
    );
    assert!(
        last.recent_events
            .iter()
            .any(|e| e.summary.contains("Oversized output line heartbeat"))
    );
    assert!(
        last.recent_events
            .iter()
            .any(|e| e.kind == MonitorEventKind::Agent && e.summary.contains("provisional"))
    );

    // Truncated / mid-stream IO error returns exact Err("provider_io").
    let failing = ChunkedReader::new(&payload, &[10]).fail_after(25);
    assert_eq!(
        drain_stream_incremental(failing, STDOUT_BYTE_LIMIT, Some(&sink)),
        Err("provider_io")
    );
}

#[test]
fn p1_06_stdout_8m_and_stderr_256k_exact_boundaries_and_overflow() {
    let dir = ScopedDir::new("p1-06");
    let mut sess = MonitorSession::start_with_config(
        &dir.0,
        make_test_meta("stream-p1-06"),
        MonitorSessionConfig {
            queue_capacity: 16,
            throttle_interval: Duration::from_secs(1),
            publisher: Some(Box::new(|_| Ok(()))),
            line_parser: Some(parse_agy_live_event),
        },
    )
    .unwrap();
    let sink = sess.sink();

    // Exact 8,000,000 bytes stdout succeeds; 8,000,001 bytes fails with provider_limit.
    let exact_stdout = vec![b'a'; STDOUT_BYTE_LIMIT as usize];
    let got_stdout =
        drain_stream_incremental(Cursor::new(&exact_stdout), STDOUT_BYTE_LIMIT, Some(&sink))
            .unwrap();
    assert_eq!(got_stdout.len() as u64, STDOUT_BYTE_LIMIT);

    let over_stdout = vec![b'a'; STDOUT_BYTE_LIMIT as usize + 1];
    assert_eq!(
        drain_stream_incremental(Cursor::new(&over_stdout), STDOUT_BYTE_LIMIT, Some(&sink)),
        Err("provider_limit")
    );

    // Exact 256,000 bytes stderr succeeds; 256,001 bytes fails with provider_limit.
    let exact_stderr = vec![b'e'; STDERR_BYTE_LIMIT as usize];
    let got_stderr =
        drain_stream_incremental(Cursor::new(&exact_stderr), STDERR_BYTE_LIMIT, None).unwrap();
    assert_eq!(got_stderr.len() as u64, STDERR_BYTE_LIMIT);

    let over_stderr = vec![b'e'; STDERR_BYTE_LIMIT as usize + 1];
    assert_eq!(
        drain_stream_incremental(Cursor::new(&over_stderr), STDERR_BYTE_LIMIT, None),
        Err("provider_limit")
    );

    // Non-UTF-8 bytes still preserved so formal UTF-8 decode catches provider_encoding.
    let non_utf8 = vec![0xff, 0xfe, b'\n'];
    let raw_bad =
        drain_stream_incremental(Cursor::new(&non_utf8), STDOUT_BYTE_LIMIT, Some(&sink)).unwrap();
    assert!(String::from_utf8(raw_bad).is_err());

    let done = sess.completion_handle();
    sess.finish(MonitorStage::FinishedSuccess);
    assert!(done.wait_timeout(Duration::from_secs(5)));
}

#[test]
fn p1_07_fault_injection_slow_write_denied_queue_full_and_worker_panic() {
    let dir = ScopedDir::new("p1-07");

    // 1. Controllable blocked slow writer + tiny queue (capacity 2): formal read AND finish
    //    complete BEFORE barrier opens, dropped_events > 0, and terminal stage is never lost!
    {
        let pub_entered = Gate::new();
        let pub_release = Gate::new();
        let pub_entered_w = Arc::clone(&pub_entered);
        let pub_release_w = Arc::clone(&pub_release);
        let blocked_once = Arc::new(AtomicBool::new(false));
        let published = Arc::new(Mutex::new(Vec::<MonitorLive>::new()));
        let pub_clone = Arc::clone(&published);
        let run_id = RunId::new("fault-slow-queue").unwrap();

        let mut sess = MonitorSession::start_with_config(
            &dir.0,
            make_test_meta(run_id.as_str()),
            MonitorSessionConfig {
                queue_capacity: 2,
                throttle_interval: Duration::from_millis(1),
                publisher: Some(Box::new(move |live| {
                    if !blocked_once.swap(true, Ordering::SeqCst) {
                        pub_entered_w.open();
                        pub_release_w.wait();
                    }
                    pub_clone.lock().unwrap().push(live.clone());
                    Ok(())
                })),
                line_parser: Some(parse_agy_live_event),
            },
        )
        .unwrap();
        let done = sess.completion_handle();
        assert!(pub_entered.wait_timeout(Duration::from_secs(5)));
        let sink = sess.sink();

        let mut flood = Vec::new();
        for i in 0..80 {
            flood.extend_from_slice(format!("{{\"event\":\"metadata\",\"seq\":{i}}}\n").as_bytes());
        }

        let raw =
            drain_stream_incremental(Cursor::new(&flood), STDOUT_BYTE_LIMIT, Some(&sink)).unwrap();
        assert_eq!(raw, flood);
        assert!(
            sess.dropped_count() > 0,
            "tiny queue under blocked writer must count dropped events"
        );

        // Caller finish returns immediately without waiting for blocked publisher barrier.
        sess.finish(MonitorStage::FinishedSuccess);
        assert!(!done.is_finished());

        // Release barrier; worker must honor terminal stage despite full queue and clean lock.
        pub_release.open();
        assert!(done.wait_timeout(Duration::from_secs(5)));
        assert_eq!(
            probe_alive_lock(&dir.0, &run_id),
            LivenessState::NotObserved
        );
        assert!(!monitor_alive_lock_path(&dir.0, &run_id).exists());
        assert!(
            published
                .lock()
                .unwrap()
                .last()
                .is_some_and(|l| l.stage == MonitorStage::FinishedSuccess)
        );
    }

    // 2. Write failure / permission denied -> formal stream succeeds unaffected & lock cleaned.
    {
        let attempts = Arc::new(AtomicUsize::new(0));
        let att_clone = Arc::clone(&attempts);
        let active = Gate::new();
        let active_w = Arc::clone(&active);
        let run_id = RunId::new("fault-denied").unwrap();
        let mut sess = MonitorSession::start_with_hooks(
            &dir.0,
            make_test_meta(run_id.as_str()),
            MonitorSessionConfig {
                queue_capacity: 16,
                throttle_interval: Duration::from_millis(1),
                publisher: Some(Box::new(move |_| {
                    att_clone.fetch_add(1, Ordering::Relaxed);
                    Err("permission_denied")
                })),
                line_parser: Some(parse_agy_live_event),
            },
            MonitorSessionHooks {
                on_active: Some(Box::new(move || active_w.open())),
                ..MonitorSessionHooks::default()
            },
        )
        .unwrap();
        let done = sess.completion_handle();
        assert!(active.wait_timeout(Duration::from_secs(5)));
        let sink = sess.sink();
        let sample = sample_agy_stream(r"D:\wt");
        let raw = drain_stream_incremental(
            Cursor::new(sample.as_bytes()),
            STDOUT_BYTE_LIMIT,
            Some(&sink),
        )
        .unwrap();
        assert_eq!(raw, sample.as_bytes());
        sess.finish(MonitorStage::FinishedSuccess);
        assert!(done.wait_timeout(Duration::from_secs(5)));
        assert!(attempts.load(Ordering::Relaxed) >= 1);
        assert!(!monitor_alive_lock_path(&dir.0, &run_id).exists());
    }

    // 3. Worker thread panic injection -> formal read & finish do not panic or hang, lock cleaned!
    {
        let active = Gate::new();
        let active_w = Arc::clone(&active);
        let run_id = RunId::new("fault-panic").unwrap();
        let mut sess = MonitorSession::start_with_hooks(
            &dir.0,
            make_test_meta(run_id.as_str()),
            MonitorSessionConfig {
                queue_capacity: 16,
                throttle_interval: Duration::from_millis(1),
                publisher: Some(Box::new(|_| panic!("injected monitor thread panic"))),
                line_parser: Some(parse_agy_live_event),
            },
            MonitorSessionHooks {
                on_active: Some(Box::new(move || active_w.open())),
                ..MonitorSessionHooks::default()
            },
        )
        .unwrap();
        let done = sess.completion_handle();
        assert!(active.wait_timeout(Duration::from_secs(5)));
        let sink = sess.sink();
        let sample = sample_agy_stream(r"D:\wt");
        let raw = drain_stream_incremental(
            Cursor::new(sample.as_bytes()),
            STDOUT_BYTE_LIMIT,
            Some(&sink),
        )
        .unwrap();
        assert_eq!(raw, sample.as_bytes());
        sess.finish(MonitorStage::FinishedSuccess);
        assert!(done.wait_timeout(Duration::from_secs(5)));
        assert_eq!(
            probe_alive_lock(&dir.0, &run_id),
            LivenessState::NotObserved
        );
        assert!(!monitor_alive_lock_path(&dir.0, &run_id).exists());
    }

    // 4. Late events after terminal stage never overwrite later/terminal stage.
    let mut agg = MonitorAggregator::new(
        RunId::new("late-stage-check").unwrap(),
        Timestamp::new("2026-04-01T10:00:00Z").unwrap(),
    );
    assert!(agg.advance_stage(
        MonitorStage::Executing,
        Timestamp::new("2026-04-01T10:00:01Z").unwrap()
    ));
    assert!(agg.advance_stage(
        MonitorStage::VerifyingWorktree,
        Timestamp::new("2026-04-01T10:00:02Z").unwrap()
    ));
    assert!(!agg.advance_stage(
        MonitorStage::Executing,
        Timestamp::new("2026-04-01T10:00:03Z").unwrap()
    ));
    assert!(agg.advance_stage(
        MonitorStage::FinishedSuccess,
        Timestamp::new("2026-04-01T10:00:04Z").unwrap()
    ));
    assert!(!agg.advance_stage(
        MonitorStage::FinishedFailure,
        Timestamp::new("2026-04-01T10:00:05Z").unwrap()
    ));
    assert_eq!(agg.stage(), MonitorStage::FinishedSuccess);
}

#[test]
fn r4_pure_parser_cross_second_stability_and_delayed_ingest_timestamps() {
    let dir = ScopedDir::new("r4-pure-time");

    // 1. Identical timestamp-less `init` parsed across a real wall-clock second boundary MUST be equal.
    let init_no_ts =
        br#"{"event":"init","conversation_id":"aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee","init":{}}"#;
    let first = parse_agy_live_event(init_no_ts).unwrap();
    thread::sleep(Duration::from_millis(1100));
    let second = parse_agy_live_event(init_no_ts).unwrap();
    assert_eq!(first, second);
    assert!(first.source_at.is_none());
    assert_eq!(first.kind, MonitorEventKind::SessionStarted);

    // 2. Missing / invalid timestamps -> source_at: None; valid timestamp -> source_at: Some.
    let valid_ts =
        parse_agy_live_event(br#"{"event":"init","timestamp":"2026-04-01T10:00:05Z","init":{}}"#)
            .unwrap();
    assert_eq!(
        valid_ts.source_at.as_ref().map(Timestamp::as_str),
        Some("2026-04-01T10:00:05Z")
    );
    for bad_ts_line in [
        &br#"{"event":"init","timestamp":"not-a-timestamp","init":{}}"#[..],
        &br#"{"event":"init","ts":"2026-99-99T00:00:00Z","init":{}}"#[..],
        &b"not-valid-json"[..],
        &[0xff, 0xfe, b'{', b'}'][..],
        &b"12345"[..],
        &br#"{"event":"future_unknown_vendor_event"}"#[..],
    ] {
        let a = parse_agy_live_event(bad_ts_line).unwrap();
        let b = parse_agy_live_event(bad_ts_line).unwrap();
        assert_eq!(a, b);
        assert!(a.source_at.is_none());
    }

    // 3. Delayed consumption preserves ingest capture timestamps for both normal and oversized
    //    lines, never regresses timestamps, and never lets delayed lines overwrite later stages.
    let pub_entered = Gate::new();
    let pub_release = Gate::new();
    let pub_entered_w = Arc::clone(&pub_entered);
    let pub_release_w = Arc::clone(&pub_release);
    let blocked_once = Arc::new(AtomicBool::new(false));
    let snapshots = Arc::new(Mutex::new(Vec::<MonitorLive>::new()));
    let snaps_w = Arc::clone(&snapshots);

    let mut sess = MonitorSession::start_with_config(
        &dir.0,
        make_test_meta("r4-delayed-ingest"),
        MonitorSessionConfig {
            queue_capacity: 32,
            throttle_interval: Duration::from_millis(1),
            publisher: Some(Box::new(move |live| {
                if !blocked_once.swap(true, Ordering::SeqCst) {
                    pub_entered_w.open();
                    pub_release_w.wait();
                }
                snaps_w.lock().unwrap().push(live.clone());
                Ok(())
            })),
            line_parser: Some(parse_agy_live_event),
        },
    )
    .unwrap();
    let done = sess.completion_handle();
    assert!(pub_entered.wait_timeout(Duration::from_secs(5)));

    let sink = sess.sink();
    let t_exec = Timestamp::new("2026-04-01T10:00:01Z").unwrap();
    let t_line = Timestamp::new("2026-04-01T10:00:05Z").unwrap();
    let t_oversized = Timestamp::new("2026-04-01T10:00:06Z").unwrap();
    let t_older = Timestamp::new("2026-04-01T10:00:02Z").unwrap();
    let t_verify = Timestamp::new("2026-04-01T10:00:10Z").unwrap();
    let t_late_active = Timestamp::new("2026-04-01T10:00:04Z").unwrap();

    sink.try_advance_stage_at(MonitorStage::Executing, t_exec);
    sink.try_send_line_at(init_no_ts.to_vec(), t_line);
    sink.try_send_oversized_heartbeat_at(t_oversized);
    sink.try_send_line_at(br#"{"event":"metadata"}"#.to_vec(), t_older);

    // Advance stage to VerifyingWorktree at 10:00:10Z, then enqueue a delayed ACTIVE step
    // captured earlier at 10:00:04Z -> stage must stay VerifyingWorktree, active_step must stay
    // None, and last_event_at must stay 10:00:10Z (never regressed, never refreshed to wall clock).
    sink.try_advance_stage_at(MonitorStage::VerifyingWorktree, t_verify.clone());
    let late_step_line = json!({
        "event": "step_update",
        "step_update": {
            "step_index": 9,
            "step_type": "tool",
            "state": "ACTIVE",
            "tool_name": "read_file",
            "tool_info": { "name": "read_file", "parameters": { "Path": "src/late.rs" } }
        }
    })
    .to_string()
    .into_bytes();
    sink.try_send_line_at(late_step_line, t_late_active);

    // Finish at exact deterministic timestamp 10:00:10Z so we verify ZERO wall-clock timestamps
    // ever enter the live snapshot during delayed consumption!
    sess.finish_at(MonitorStage::FinishedSuccess, t_verify);
    pub_release.open();
    assert!(done.wait_timeout(Duration::from_secs(5)));

    let recorded = snapshots.lock().unwrap();
    let final_snap = recorded.last().unwrap();
    assert_eq!(final_snap.stage, MonitorStage::FinishedSuccess);
    assert!(final_snap.active_step.is_none());
    assert_eq!(
        final_snap.last_event_at.as_ref().map(Timestamp::as_str),
        Some("2026-04-01T10:00:10Z")
    );
    assert_eq!(final_snap.updated_at.as_str(), "2026-04-01T10:00:10Z");

    // Verify captured timestamps on the delayed events themselves (NOT wall clock!).
    assert!(final_snap.recent_events.iter().any(|ev| {
        ev.kind == MonitorEventKind::SessionStarted && ev.at.as_str() == "2026-04-01T10:00:05Z"
    }));
    assert!(final_snap.recent_events.iter().any(|ev| {
        ev.summary.contains("Oversized output line heartbeat")
            && ev.at.as_str() == "2026-04-01T10:00:06Z"
    }));

    // Also verify delayed consumption BEFORE terminal stage preserves 10:00:06Z as last_event_at.
    let mut agg = MonitorAggregator::new(
        RunId::new("r4-agg-capture").unwrap(),
        Timestamp::new("2026-04-01T10:00:00Z").unwrap(),
    );
    agg.advance_stage(
        MonitorStage::Executing,
        Timestamp::new("2026-04-01T10:00:01Z").unwrap(),
    );
    agg.record_event(
        parse_agy_live_event(init_no_ts)
            .unwrap()
            .into_normalized(Timestamp::new("2026-04-01T10:00:05Z").unwrap()),
    );
    agg.record_event(pairtern::monitor::NormalizedMonitorEvent::new(
        Timestamp::new("2026-04-01T10:00:06Z").unwrap(),
        MonitorEventKind::Heartbeat,
        "Oversized output line heartbeat",
        None,
    ));
    // Older event must not regress last_event_at.
    agg.record_event(
        parse_agy_live_event(br#"{"event":"metadata"}"#)
            .unwrap()
            .into_normalized(Timestamp::new("2026-04-01T10:00:03Z").unwrap()),
    );
    let snap_mid = agg.snapshot_live();
    assert_eq!(
        snap_mid.last_event_at.as_ref().map(Timestamp::as_str),
        Some("2026-04-01T10:00:06Z")
    );
    assert_eq!(snap_mid.updated_at.as_str(), "2026-04-01T10:00:06Z");

    // Stage advances to VerifyingWorktree -> delayed ACTIVE event cannot revert stage or set active_step.
    agg.advance_stage(
        MonitorStage::VerifyingWorktree,
        Timestamp::new("2026-04-01T10:00:10Z").unwrap(),
    );
    agg.record_event(
        parse_agy_live_event(
            json!({
                "event": "step_update",
                "step_update": {
                    "step_index": 3,
                    "step_type": "tool",
                    "state": "ACTIVE",
                    "tool_name": "read_file",
                    "tool_info": { "name": "read_file", "parameters": { "Path": "src/delayed.rs" } }
                }
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap()
        .into_normalized(Timestamp::new("2026-04-01T10:00:04Z").unwrap()),
    );
    let snap_post_verify = agg.snapshot_live();
    assert_eq!(snap_post_verify.stage, MonitorStage::VerifyingWorktree);
    assert!(snap_post_verify.active_step.is_none());
    assert_eq!(
        snap_post_verify
            .last_event_at
            .as_ref()
            .map(Timestamp::as_str),
        Some("2026-04-01T10:00:10Z")
    );
}
