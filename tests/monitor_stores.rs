#![cfg(windows)]
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use pairtern::development::Proposal;
use pairtern::monitor::MonitorActor;
use pairtern::monitor_stores::{
    KNOWN_STORES_FILE_NAME, KNOWN_STORES_SCHEMA, MAX_KNOWN_STORES, MAX_KNOWN_STORES_BYTES,
    OpaqueStoreDirectory, known_stores_dir, known_stores_path, read_known_stores_readonly,
    register_known_store_sync, spawn_register_known_store, spawn_register_known_store_with_hook,
};
use pairtern::monitor_web::{MonitorServerConfig, MonitorStoreMode, MonitorWebServer};
use pairtern::native::execute_proposal_monitored_with_on_run_created;
use pairtern::native::worktree::{WorktreeRequest, execute_worktree_with_deps_and_on_run_created};
use pairtern::trusted::{OriginBinding, TransportObservation};
use pairtern::{
    RUN_FILE, RUNS_DIR_NAME, RunId, STORE_DIR_NAME, SimulationScenario, compute_sha256_digest,
    query_monitor_snapshot, run_simulation,
};
use serde_json::{Value, json};

const ORIGIN_UUID: &str = "11111111-2222-4333-8444-555555555555";
const AGY_SESSION_UUID: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
const TEST_MODEL: &str = "gemini-4-neon-high";
static SEQ: AtomicU64 = AtomicU64::new(1);

struct ScopedDir(PathBuf);

impl ScopedDir {
    fn new(label: &str) -> Self {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..512 {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("pairtern-mon-stores-{label}-{pid}-{n}"));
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

fn http_get(port: u16, target: &str) -> (u16, String, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect loopback");
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let req =
        format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8(raw).expect("utf8 http response");
    let (head, body) = text.split_once("\r\n\r\n").expect("http framing");
    let status = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u16>()
        .unwrap();
    (status, head.to_string(), body.to_string())
}

fn setup_fake_linked_worktree(root: &Path) -> PathBuf {
    let main_git = root.join("main-repo-git").join("worktrees").join("wt1");
    let wt_dir = root.join("linked-wt1");
    fs::create_dir_all(&main_git).unwrap();
    fs::create_dir_all(wt_dir.join("src")).unwrap();
    fs::write(
        wt_dir.join("src").join("lib.rs"),
        "pub fn base() -> u32 { 1 }\n",
    )
    .unwrap();
    fs::write(
        wt_dir.join(".git"),
        format!("gitdir: {}\n", main_git.display()),
    )
    .unwrap();
    fs::write(
        main_git.join("gitdir"),
        format!("{}\n", wt_dir.join(".git").display()),
    )
    .unwrap();
    wt_dir
}

fn synthetic_worktree_ndjson(cwd: &Path) -> String {
    let cwd_str = cwd.to_str().unwrap();
    let init = json!({
        "event": "init",
        "conversation_id": AGY_SESSION_UUID,
        "init": {
            "model": TEST_MODEL,
            "permission_mode": "request-review",
            "cwd": cwd_str
        }
    });
    let result = json!({
        "event": "result",
        "conversation_id": AGY_SESSION_UUID,
        "result": {
            "conversation_id": AGY_SESSION_UUID,
            "status": "SUCCESS",
            "response": "updated lib.rs",
            "finished_reason": "stop",
            "usage": { "total_tokens": 42 }
        }
    });
    format!("{init}\n{result}\n")
}

#[test]
fn p2_15_known_stores_dedup_max_ten_atomic_replace_and_corrupt_degradation() {
    let fx = ScopedDir::new("p2-15");
    let home = fx.path().join("home");
    fs::create_dir_all(&home).unwrap();

    let mut dirs = Vec::new();
    for i in 0..12usize {
        let d = fx.path().join(format!("store-{i:02}"));
        fs::create_dir_all(&d).unwrap();
        register_known_store_sync(&home, &d).expect("register store");
        dirs.push(d);
    }

    let reg_path = known_stores_path(&home);
    let raw_bytes = fs::read(&reg_path).unwrap();
    assert!((raw_bytes.len() as u64) <= MAX_KNOWN_STORES_BYTES);

    // Ensure no leftover temp files remain in .pairtern-live.
    for entry in fs::read_dir(known_stores_dir(&home)).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(
            !name.starts_with(".known_stores.tmp."),
            "leftover temp file found: {name}"
        );
    }

    let loaded = read_known_stores_readonly(&home);
    assert!(!loaded.degraded);
    assert_eq!(loaded.entries.len(), MAX_KNOWN_STORES);
    assert!(loaded.entries[0].path.ends_with("store-11"));
    assert!(loaded.entries[9].path.ends_with("store-02"));

    // Re-registering an existing store with uppercase variant deduplicates and moves to front.
    let upper_variant = PathBuf::from(dirs[5].to_str().unwrap().to_ascii_uppercase());
    register_known_store_sync(&home, &upper_variant).expect("re-register uppercase");
    let loaded_dedup = read_known_stores_readonly(&home);
    assert!(!loaded_dedup.degraded);
    assert_eq!(loaded_dedup.entries.len(), MAX_KNOWN_STORES);
    assert!(
        loaded_dedup.entries[0]
            .path
            .to_ascii_lowercase()
            .ends_with("store-05")
    );

    // Corrupt file degrades safely on read-only load without modifying bytes.
    fs::write(&reg_path, b"{not-valid-json").unwrap();
    let before_corrupt = compute_sha256_digest(&fs::read(&reg_path).unwrap());
    let degraded = read_known_stores_readonly(&home);
    assert!(degraded.degraded);
    assert!(degraded.entries.is_empty());
    assert_eq!(
        compute_sha256_digest(&fs::read(&reg_path).unwrap()),
        before_corrupt,
        "read_known_stores_readonly must never modify corrupt files"
    );

    // Oversized file degrades safely.
    let huge = vec![b' '; (MAX_KNOWN_STORES_BYTES + 64) as usize];
    fs::write(&reg_path, &huge).unwrap();
    let degraded_huge = read_known_stores_readonly(&home);
    assert!(degraded_huge.degraded);
    assert!(degraded_huge.entries.is_empty());

    // Junction store root must never be registered.
    let junc = fx.path().join("store-junc");
    let mk = Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            junc.to_str().unwrap(),
            dirs[0].to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(mk.success());
    assert!(register_known_store_sync(&home, &junc).is_err());
    let _ = fs::remove_dir(&junc);
}

#[test]
fn v2_03_concurrent_registration_preserves_updates_without_loss() {
    let fx = ScopedDir::new("v2-03-conc");
    let home = fx.path().join("home");
    fs::create_dir_all(&home).unwrap();

    let mut dirs = Vec::new();
    for i in 0..6usize {
        let d = fx.path().join(format!("conc-store-{i}"));
        fs::create_dir_all(&d).unwrap();
        dirs.push(d);
    }

    let mut handles = Vec::new();
    for d in &dirs {
        let h = home.clone();
        let target = d.clone();
        handles.push(thread::spawn(move || {
            register_known_store_sync(&h, &target).expect("concurrent register succeeds");
        }));
    }
    for h in handles {
        h.join().expect("thread join");
    }

    let loaded = read_known_stores_readonly(&home);
    assert!(!loaded.degraded);
    assert_eq!(
        loaded.entries.len(),
        6,
        "all 6 concurrent registrations must be preserved without lost updates"
    );
}

#[test]
fn v2_02_scheme_b_async_registration_before_worker_finishes_for_develop_bundle_worktree() {
    for mode in ["develop", "bundle", "worktree"] {
        let fx = ScopedDir::new(&format!("v2-02-{mode}"));
        let home = fx.path().join("home");
        let explicit_store = fx.path().join(format!("explicit-{mode}"));
        let bare_cwd = fx.path().join("empty-cwd");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&explicit_store).unwrap();
        fs::create_dir_all(&bare_cwd).unwrap();

        let server = MonitorWebServer::bind(
            MonitorStoreMode::AutoCwd {
                cwd: bare_cwd.clone(),
                home_dir: Some(home.clone()),
            },
            MonitorServerConfig {
                initial_connect_timeout: Duration::from_secs(10),
                idle_timeout: Duration::from_secs(10),
                cache_ttl: Duration::from_millis(50),
                ..MonitorServerConfig::default()
            },
        )
        .expect("bind bare monitor")
        .spawn()
        .expect("spawn bare monitor");

        // Initially bare monitor in empty dir shows selection_required with empty known_stores.
        let (st0, _, body0) = http_get(server.port(), "/api/snapshot");
        assert_eq!(st0, 200);
        let v0: Value = serde_json::from_str(&body0).unwrap();
        assert_eq!(v0["selection_required"], true);
        assert!(v0["snapshot"].is_null());
        assert_eq!(v0["known_stores"].as_array().unwrap().len(), 0);

        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let run_id = RunId::new(format!("v202-{mode}-run-01")).unwrap();

        let worker_thread = if mode == "worktree" {
            let wt_dir = setup_fake_linked_worktree(fx.path());
            let store_clone = explicit_store.clone();
            let home_clone = home.clone();
            let rid = run_id.clone();
            thread::spawn(move || {
                let origin = OriginBinding::resolve(Some(ORIGIN_UUID)).unwrap();
                let req = WorktreeRequest {
                    worktree: wt_dir.to_str().unwrap().to_string(),
                    prompt: "Update src/lib.rs".to_string(),
                    allowed: vec!["src/lib.rs".to_string()],
                    timeout_secs: 60,
                    task_code: None,
                    task_title: None,
                };
                execute_worktree_with_deps_and_on_run_created(
                    &store_clone,
                    &origin,
                    rid,
                    &req,
                    TEST_MODEL,
                    Some(move |base: &Path| {
                        spawn_register_known_store(home_clone, base.to_path_buf());
                    }),
                    move |cwd, _prompt, _timeout| {
                        let _ = entered_tx.send(());
                        let _ = release_rx.recv_timeout(Duration::from_secs(5));
                        fs::write(
                            cwd.join("src").join("lib.rs"),
                            "pub fn base() -> u32 { 2 }\n",
                        )
                        .unwrap();
                        Ok(synthetic_worktree_ndjson(cwd))
                    },
                    |_req| TransportObservation::CleanExit,
                )
            })
        } else {
            let store_clone = explicit_store.clone();
            let home_clone = home.clone();
            let rid = run_id.clone();
            let mode_owned = mode.to_string();
            thread::spawn(move || {
                let origin = OriginBinding::resolve(Some(ORIGIN_UUID)).unwrap();
                execute_proposal_monitored_with_on_run_created(
                    &store_clone,
                    &origin,
                    rid,
                    &mode_owned,
                    "Propose a clean update",
                    MonitorActor::sanitized("codex", "Codex", None),
                    MonitorActor::sanitized("gemini", "Gemini", Some(TEST_MODEL)),
                    Some(move |base: &Path| {
                        spawn_register_known_store(home_clone, base.to_path_buf());
                    }),
                    move |_prompt, _sink| {
                        let _ = entered_tx.send(());
                        let _ = release_rx.recv_timeout(Duration::from_secs(5));
                        Ok(Proposal {
                            text: "clean proposal".to_string(),
                            model: TEST_MODEL.to_string(),
                            total_tokens: Some(12),
                        })
                    },
                    |_req| TransportObservation::CleanExit,
                )
            })
        };

        // Wait until worker has started (meaning create_run already succeeded, worker still blocked).
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker entered");

        // Formal run.json MUST already exist on disk while worker is still running.
        assert!(
            explicit_store
                .join(STORE_DIR_NAME)
                .join(RUNS_DIR_NAME)
                .join(run_id.as_str())
                .join(RUN_FILE)
                .is_file(),
            "run.json must exist before worker completes for {mode}"
        );

        // Already-open bare monitor refreshes and discovers the registered root BEFORE worker completes.
        let deadline = Instant::now() + Duration::from_secs(3);
        let discovered_token = loop {
            let (st, _, body) = http_get(server.port(), "/api/snapshot");
            assert_eq!(st, 200);
            let val: Value = serde_json::from_str(&body).unwrap();
            // Bare monitor must NOT auto-select or display runs until user explicitly selects.
            assert_eq!(val["selection_required"], true);
            assert!(val["snapshot"].is_null());
            if let Some(first) = val["known_stores"].as_array().and_then(|arr| arr.first()) {
                break first["token"].as_str().unwrap().to_string();
            }
            assert!(
                Instant::now() < deadline,
                "known store was not discovered while {mode} worker was still running"
            );
            thread::sleep(Duration::from_millis(40));
        };

        // Explicit user selection via opaque token reveals the in-progress formal run.
        let (st_sel, _, body_sel) = http_get(
            server.port(),
            &format!("/api/snapshot?store={discovered_token}"),
        );
        assert_eq!(st_sel, 200);
        let v_sel: Value = serde_json::from_str(&body_sel).unwrap();
        assert_eq!(v_sel["selection_required"], false);
        let runs = v_sel["snapshot"]["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["run_id"], run_id.as_str());
        assert_eq!(runs[0]["formal_state"], "created");

        // Release worker barrier so formal delivery and notification finish cleanly.
        release_tx.send(()).unwrap();
        let report = worker_thread
            .join()
            .expect("worker thread join")
            .expect("dispatch succeeds");
        assert!(report.notification_accepted());

        // Wait briefly past cache TTL and verify delivered state is visible.
        thread::sleep(Duration::from_millis(80));
        let (st_done, _, body_done) = http_get(
            server.port(),
            &format!("/api/snapshot?store={discovered_token}"),
        );
        assert_eq!(st_done, 200);
        let v_done: Value = serde_json::from_str(&body_done).unwrap();
        assert_eq!(
            v_done["snapshot"]["runs"][0]["formal_state"],
            "awaiting_review"
        );

        server.shutdown();
        server.join();
    }
}

#[test]
fn v2_02_explicit_store_root_cannot_read_other_registered_roots() {
    let fx = ScopedDir::new("v2-02-explicit");
    let home = fx.path().join("home");
    let store_a = fx.path().join("store-a");
    let store_b = fx.path().join("store-b");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&store_a).unwrap();
    fs::create_dir_all(&store_b).unwrap();

    run_simulation(&store_a, SimulationScenario::Correct, None).unwrap();
    run_simulation(&store_b, SimulationScenario::Flawed, None).unwrap();
    register_known_store_sync(&home, &store_a).unwrap();
    register_known_store_sync(&home, &store_b).unwrap();

    let server = MonitorWebServer::bind(
        MonitorStoreMode::Explicit(store_a.clone()),
        MonitorServerConfig::default(),
    )
    .unwrap()
    .spawn()
    .unwrap();

    let (st, _, body) = http_get(server.port(), "/api/snapshot");
    assert_eq!(st, 200);
    let val: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(val["store_binding_mode"], "explicit");
    assert_eq!(val["known_stores"].as_array().unwrap().len(), 0);
    assert_eq!(val["snapshot"]["total_runs"], 1);
    assert_eq!(
        val["snapshot"]["runs"][0]["resolution_decision"],
        "accepted"
    );

    // Foreign opaque token or raw path rejected with 403.
    let (st_foreign, _, _) = http_get(server.port(), "/api/snapshot?store=st_0123456789abcdef");
    assert_eq!(st_foreign, 403);
    let (st_raw, _, _) = http_get(server.port(), "/api/snapshot?store=store-b");
    assert_eq!(st_raw, 403);

    server.shutdown();
    server.join();
}

#[test]
fn v2_03_fault_injected_registration_never_blocks_or_breaks_formal_delivery_and_zero_reg_on_excluded()
 {
    let fx = ScopedDir::new("v2-03-faults");
    let home_blocked = fx.path().join("home-blocked");
    let home_unsafe = fx.path().join("home-unsafe");
    let store_a = fx.path().join("store-a");
    let store_b = fx.path().join("store-b");
    let store_c = fx.path().join("store-c");
    fs::create_dir_all(&home_blocked).unwrap();
    fs::create_dir_all(&home_unsafe).unwrap();
    fs::create_dir_all(&store_a).unwrap();
    fs::create_dir_all(&store_b).unwrap();
    fs::create_dir_all(&store_c).unwrap();

    // Create a regular file at `.pairtern-live` to force directory creation / write failure.
    fs::write(known_stores_dir(&home_unsafe), b"blocking-file").unwrap();

    let origin = OriginBinding::resolve(Some(ORIGIN_UUID)).unwrap();

    // 1. Blocked registration hook: formal delivery & notification MUST complete immediately
    //    while the background registration thread is still blocked!
    let (reg_started_tx, reg_started_rx) = mpsc::channel::<()>();
    let (unblock_reg_tx, unblock_reg_rx) = mpsc::channel::<()>();
    let hb = home_blocked.clone();
    let rid1 = RunId::new("v203-blocked-reg-01").unwrap();
    let start_instant = Instant::now();
    let rep1 = execute_proposal_monitored_with_on_run_created(
        &store_a,
        &origin,
        rid1,
        "develop",
        "Prompt with blocked registration",
        MonitorActor::sanitized("codex", "Codex", None),
        MonitorActor::sanitized("gemini", "Gemini", Some(TEST_MODEL)),
        Some(move |base: &Path| {
            spawn_register_known_store_with_hook(hb, base.to_path_buf(), move || {
                let _ = reg_started_tx.send(());
                let _ = unblock_reg_rx.recv_timeout(Duration::from_secs(5));
            });
        }),
        |_p, _s| {
            Ok(Proposal {
                text: "ok".to_string(),
                model: TEST_MODEL.to_string(),
                total_tokens: Some(10),
            })
        },
        |_req| TransportObservation::CleanExit,
    )
    .expect("formal path must succeed while registration thread is blocked");
    assert!(rep1.notification_accepted());
    assert!(
        start_instant.elapsed() < Duration::from_secs(2),
        "formal path must not wait for blocked registration thread"
    );
    // Confirm the registration thread actually ran and unblock it cleanly.
    reg_started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("registration thread started");
    let _ = unblock_reg_tx.send(());

    // 2. Unsafe/unwritable .pairtern-live target: formal delivery succeeds independently.
    let hu = home_unsafe.clone();
    let rid2 = RunId::new("v203-unsafe-dir-01").unwrap();
    let rep2 = execute_proposal_monitored_with_on_run_created(
        &store_b,
        &origin,
        rid2.clone(),
        "develop",
        "Prompt with unsafe home",
        MonitorActor::sanitized("codex", "Codex", None),
        MonitorActor::sanitized("gemini", "Gemini", Some(TEST_MODEL)),
        Some(move |base: &Path| {
            spawn_register_known_store(hu, base.to_path_buf());
        }),
        |_p, _s| {
            Ok(Proposal {
                text: "ok".to_string(),
                model: TEST_MODEL.to_string(),
                total_tokens: Some(10),
            })
        },
        |_req| TransportObservation::CleanExit,
    )
    .expect("formal path must succeed even when registration dir is unsafe");
    assert!(rep2.notification_accepted());

    // 3. Duplicate run_id causes create_run failure -> on_run_created MUST NOT fire!
    let hook_calls = Arc::new(AtomicUsize::new(0));
    let hook_calls_clone = Arc::clone(&hook_calls);
    let dup_res = execute_proposal_monitored_with_on_run_created(
        &store_b,
        &origin,
        rid2,
        "develop",
        "Duplicate run id must fail create_run",
        MonitorActor::sanitized("codex", "Codex", None),
        MonitorActor::sanitized("gemini", "Gemini", Some(TEST_MODEL)),
        Some(move |_base: &Path| {
            hook_calls_clone.fetch_add(1, Ordering::SeqCst);
        }),
        |_p, _s| panic!("worker must not run on create_run failure"),
        |_req| panic!("transport must not run on create_run failure"),
    );
    assert!(dup_res.is_err());
    assert_eq!(
        hook_calls.load(Ordering::SeqCst),
        0,
        "failed create_run must trigger zero registration"
    );

    // 4. Simulation & read-only monitor queries never create known_stores.json.
    let home_clean = fx.path().join("home-clean");
    fs::create_dir_all(&home_clean).unwrap();
    run_simulation(&store_c, SimulationScenario::Correct, None).unwrap();
    let _ = query_monitor_snapshot(&store_c, 50).unwrap();
    let loaded_clean = read_known_stores_readonly(&home_clean);
    assert!(!loaded_clean.degraded);
    assert!(loaded_clean.entries.is_empty());
    assert!(!known_stores_dir(&home_clean).exists());
    assert!(!home_clean.join(KNOWN_STORES_FILE_NAME).exists());
}

fn tree_digest_snapshot(root: &Path) -> BTreeMap<String, Option<String>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                out.insert(rel.clone(), None);
                stack.push((path, rel));
            } else if meta.is_file() {
                let bytes = fs::read(&path).unwrap();
                out.insert(rel, Some(compute_sha256_digest(&bytes).to_string()));
            }
        }
    }
    out
}

fn write_known_stores_fixture(home: &Path, paths: &[&Path]) {
    let live_dir = known_stores_dir(home);
    fs::create_dir_all(&live_dir).unwrap();
    let stores: Vec<Value> = paths
        .iter()
        .map(|p| {
            json!({
                "path": p.to_str().unwrap(),
                "last_seen_at": "2026-04-01T12:00:00Z"
            })
        })
        .collect();
    let doc = json!({
        "schema": KNOWN_STORES_SCHEMA,
        "stores": stores
    });
    fs::write(
        known_stores_path(home),
        serde_json::to_vec_pretty(&doc).unwrap(),
    )
    .unwrap();
}

#[test]
fn r3_known_store_invalidation_matrix_ab_empty_corrupt_evict_invalid_explicit_cwd_and_readonly() {
    let fx = ScopedDir::new("r3-matrix");
    let home = fx.path().join("home");
    let store_a = fx.path().join("store-a");
    let store_b = fx.path().join("store-b");
    let store_c = fx.path().join("store-c");
    let store_cwd = fx.path().join("store-cwd");
    let bare_cwd = fx.path().join("bare-cwd");
    for d in [&home, &store_a, &store_b, &store_c, &store_cwd, &bare_cwd] {
        fs::create_dir_all(d).unwrap();
    }

    let rep_a1 = run_simulation(&store_a, SimulationScenario::Correct, None).unwrap();
    let rep_a2 = run_simulation(&store_a, SimulationScenario::Flawed, None).unwrap();
    let rep_b1 = run_simulation(&store_b, SimulationScenario::Failure, None).unwrap();
    let rep_c1 = run_simulation(&store_c, SimulationScenario::Correct, None).unwrap();
    let rep_cwd = run_simulation(&store_cwd, SimulationScenario::Correct, None).unwrap();

    // 1. Direct OpaqueStoreDirectory pruning check on manifest change.
    register_known_store_sync(&home, &store_a).unwrap();
    register_known_store_sync(&home, &store_b).unwrap();
    let mut dir = OpaqueStoreDirectory::new();
    let (opts1, deg1) = dir.refresh_from_home(Some(&home));
    assert!(!deg1);
    assert_eq!(opts1.len(), 2);
    let dir_tok_a = opts1
        .iter()
        .find(|o| o.path_display.contains("store-a"))
        .unwrap()
        .token
        .clone();
    let dir_tok_b = opts1
        .iter()
        .find(|o| o.path_display.contains("store-b"))
        .unwrap()
        .token
        .clone();
    assert!(dir.resolve_token(&dir_tok_a).is_some());
    assert!(dir.resolve_token(&dir_tok_b).is_some());

    write_known_stores_fixture(&home, &[&store_b]);
    let (opts2, deg2) = dir.refresh_from_home(Some(&home));
    assert!(!deg2);
    assert_eq!(opts2.len(), 1);
    assert!(dir.resolve_token(&dir_tok_a).is_none());
    assert!(dir.resolve_token(&dir_tok_b).is_some());
    assert_eq!(opts2[0].token, dir_tok_b);

    // 2. End-to-end AutoCwd server with A/B stores and long cache TTL.
    write_known_stores_fixture(&home, &[&store_a, &store_b]);
    let server = MonitorWebServer::bind(
        MonitorStoreMode::AutoCwd {
            cwd: bare_cwd.clone(),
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

    let (st_init, _, body_init) = http_get(port, "/api/snapshot");
    assert_eq!(st_init, 200);
    let v_init: Value = serde_json::from_str(&body_init).unwrap();
    let stores_init = v_init["known_stores"].as_array().unwrap();
    assert_eq!(stores_init.len(), 2);
    let tok_a = stores_init
        .iter()
        .find(|s| s["path_display"].as_str().unwrap().contains("store-a"))
        .unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();
    let tok_b = stores_init
        .iter()
        .find(|s| s["path_display"].as_str().unwrap().contains("store-b"))
        .unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();

    // Select A and hit cache.
    let (st_a1, _, body_a1) = http_get(port, &format!("/api/snapshot?store={tok_a}"));
    assert_eq!(st_a1, 200);
    let v_a1: Value = serde_json::from_str(&body_a1).unwrap();
    assert_eq!(v_a1["snapshot"]["total_runs"], 2);
    assert_eq!(v_a1["served_from_cache"], false);

    let (st_a2, _, body_a2) = http_get(port, &format!("/api/snapshot?store={tok_a}"));
    assert_eq!(st_a2, 200);
    let v_a2: Value = serde_json::from_str(&body_a2).unwrap();
    assert_eq!(v_a2["served_from_cache"], true);

    // Fixture removes A, keeping B. Snapshot directory digests before monitor reads.
    write_known_stores_fixture(&home, &[&store_b]);
    let snap_home = tree_digest_snapshot(&home);
    let snap_a = tree_digest_snapshot(&store_a);
    let snap_b = tree_digest_snapshot(&store_b);
    let snap_cwd = tree_digest_snapshot(&bare_cwd);

    // FIRST request with old tok_a MUST fail immediately with 403 and zero old data.
    let (st_stale_a, _, body_stale_a) = http_get(port, &format!("/api/snapshot?store={tok_a}"));
    assert_eq!(st_stale_a, 403);
    assert_eq!(
        serde_json::from_str::<Value>(&body_stale_a).unwrap()["error"],
        "store_selection_invalid"
    );
    assert!(!body_stale_a.contains(rep_a1.run_id.as_str()));
    assert!(!body_stale_a.contains(rep_a2.run_id.as_str()));
    assert!(!body_stale_a.contains(rep_b1.run_id.as_str()));

    // Keepalive with stale token is also rejected.
    let (st_ka_stale, _, _) = http_get(port, &format!("/api/snapshot?store={tok_a}&keepalive=1"));
    assert_eq!(st_ka_stale, 403);

    // Refresh picker: A is gone, B remains with stable token and works cleanly.
    let (st_ref, _, body_ref) = http_get(port, "/api/snapshot");
    assert_eq!(st_ref, 200);
    let v_ref: Value = serde_json::from_str(&body_ref).unwrap();
    assert_eq!(v_ref["selection_required"], true);
    assert!(v_ref["snapshot"].is_null());
    let ref_stores = v_ref["known_stores"].as_array().unwrap();
    assert_eq!(ref_stores.len(), 1);
    assert_eq!(ref_stores[0]["token"], tok_b);

    let (st_b, _, body_b) = http_get(port, &format!("/api/snapshot?store={tok_b}"));
    assert_eq!(st_b, 200);
    let v_b: Value = serde_json::from_str(&body_b).unwrap();
    assert_eq!(v_b["snapshot"]["total_runs"], 1);
    assert_eq!(v_b["snapshot"]["runs"][0]["run_id"], rep_b1.run_id.as_str());
    assert!(!body_b.contains(rep_a1.run_id.as_str()));

    // Strict zero-write verification across all read operations.
    assert_eq!(tree_digest_snapshot(&home), snap_home);
    assert_eq!(tree_digest_snapshot(&store_a), snap_a);
    assert_eq!(tree_digest_snapshot(&store_b), snap_b);
    assert_eq!(tree_digest_snapshot(&bare_cwd), snap_cwd);

    // 3. Manifest cleared -> B's token immediately rejected even when cached.
    let (st_b_hit, _, body_b_hit) = http_get(port, &format!("/api/snapshot?store={tok_b}"));
    assert_eq!(st_b_hit, 200);
    assert_eq!(
        serde_json::from_str::<Value>(&body_b_hit).unwrap()["served_from_cache"],
        true
    );
    write_known_stores_fixture(&home, &[]);
    let (st_b_cleared, _, body_b_cleared) = http_get(port, &format!("/api/snapshot?store={tok_b}"));
    assert_eq!(st_b_cleared, 403);
    assert!(!body_b_cleared.contains(rep_b1.run_id.as_str()));

    // 4. Corrupt manifest -> previously cached root immediately rejected, file untouched.
    write_known_stores_fixture(&home, &[&store_a]);
    let (st_a_ok, _, _) = http_get(port, &format!("/api/snapshot?store={tok_a}"));
    assert_eq!(st_a_ok, 200);
    let reg_path = known_stores_path(&home);
    fs::write(&reg_path, b"{corrupt-known-stores").unwrap();
    let corrupt_digest = compute_sha256_digest(&fs::read(&reg_path).unwrap());
    let (st_a_corrupt, _, body_a_corrupt) = http_get(port, &format!("/api/snapshot?store={tok_a}"));
    assert_eq!(st_a_corrupt, 403);
    assert!(!body_a_corrupt.contains(rep_a1.run_id.as_str()));
    let (st_ref_corrupt, _, body_ref_corrupt) = http_get(port, "/api/snapshot");
    assert_eq!(st_ref_corrupt, 200);
    let v_ref_corrupt: Value = serde_json::from_str(&body_ref_corrupt).unwrap();
    assert_eq!(v_ref_corrupt["known_stores_degraded"], true);
    assert_eq!(v_ref_corrupt["known_stores"].as_array().unwrap().len(), 0);
    assert_eq!(
        compute_sha256_digest(&fs::read(&reg_path).unwrap()),
        corrupt_digest,
        "corrupt manifest must never be modified by monitor reads"
    );

    // 5. Eviction past 10-entry cap -> evicted root A immediately rejected, remaining root works.
    write_known_stores_fixture(&home, &[&store_a]);
    let (st_a_pre_evict, _, _) = http_get(port, &format!("/api/snapshot?store={tok_a}"));
    assert_eq!(st_a_pre_evict, 200);
    for i in 0..MAX_KNOWN_STORES {
        let extra = fx.path().join(format!("evict-{i:02}"));
        fs::create_dir_all(&extra).unwrap();
        register_known_store_sync(&home, &extra).unwrap();
    }
    let (st_a_evicted, _, body_a_evicted) = http_get(port, &format!("/api/snapshot?store={tok_a}"));
    assert_eq!(st_a_evicted, 403);
    assert!(!body_a_evicted.contains(rep_a1.run_id.as_str()));
    let (st_ev_list, _, body_ev_list) = http_get(port, "/api/snapshot");
    assert_eq!(st_ev_list, 200);
    let v_ev_list: Value = serde_json::from_str(&body_ev_list).unwrap();
    assert_eq!(
        v_ev_list["known_stores"].as_array().unwrap().len(),
        MAX_KNOWN_STORES
    );
    let tok_newest = v_ev_list["known_stores"][0]["token"]
        .as_str()
        .unwrap()
        .to_string();
    let (st_newest, _, _) = http_get(port, &format!("/api/snapshot?store={tok_newest}"));
    assert_eq!(st_newest, 200);

    // 6. Store directory deleted on disk while still in manifest -> immediately rejected.
    write_known_stores_fixture(&home, &[&store_c]);
    let (st_c_list, _, body_c_list) = http_get(port, "/api/snapshot");
    assert_eq!(st_c_list, 200);
    let tok_c = serde_json::from_str::<Value>(&body_c_list).unwrap()["known_stores"][0]["token"]
        .as_str()
        .unwrap()
        .to_string();
    let (st_c_ok, _, body_c_ok) = http_get(port, &format!("/api/snapshot?store={tok_c}"));
    assert_eq!(st_c_ok, 200);
    assert!(body_c_ok.contains(rep_c1.run_id.as_str()));
    fs::remove_dir_all(&store_c).unwrap();
    let (st_c_gone, _, body_c_gone) = http_get(port, &format!("/api/snapshot?store={tok_c}"));
    assert_eq!(st_c_gone, 403);
    assert!(!body_c_gone.contains(rep_c1.run_id.as_str()));

    // 7. Arbitrary path inputs rejected cleanly.
    for bad in [
        "/api/snapshot?store=st_ffffffffffffffff",
        "/api/snapshot?store=store-b",
        "/api/snapshot?store=..%5Cstore-b",
    ] {
        let (st_bad, _, _) = http_get(port, bad);
        assert!(matches!(st_bad, 400 | 403));
    }

    server.shutdown();
    server.join();

    // 8. Independent `cwd` local store source survives manifest removal/corruption,
    //    while removing a selected known store rejects its stale token without silent switch.
    write_known_stores_fixture(&home, &[&store_a]);
    let cwd_srv = MonitorWebServer::bind(
        MonitorStoreMode::AutoCwd {
            cwd: store_cwd.clone(),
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
    let cwd_port = cwd_srv.port();

    let (st_cwd0, _, body_cwd0) = http_get(cwd_port, "/api/snapshot");
    assert_eq!(st_cwd0, 200);
    let v_cwd0: Value = serde_json::from_str(&body_cwd0).unwrap();
    assert_eq!(v_cwd0["store_binding_mode"], "cwd");
    assert_eq!(
        v_cwd0["snapshot"]["runs"][0]["run_id"],
        rep_cwd.run_id.as_str()
    );
    let tok_cwd = v_cwd0["active_store"]["token"]
        .as_str()
        .unwrap()
        .to_string();
    let tok_a_on_cwd = v_cwd0["known_stores"][0]["token"]
        .as_str()
        .unwrap()
        .to_string();

    // Switch from cwd to known store A.
    let (st_sw_a, _, body_sw_a) =
        http_get(cwd_port, &format!("/api/snapshot?store={tok_a_on_cwd}"));
    assert_eq!(st_sw_a, 200);
    assert!(body_sw_a.contains(rep_a1.run_id.as_str()));

    // Corrupt manifest: stale tok_a MUST return 403 (no silent switch), while tok_cwd & recovery `/api/snapshot` keep serving cwd!
    fs::write(known_stores_path(&home), b"broken-json").unwrap();
    let snap_cwd_home = tree_digest_snapshot(&home);
    let snap_cwd_store = tree_digest_snapshot(&store_cwd);

    let (st_sw_stale, _, body_sw_stale) =
        http_get(cwd_port, &format!("/api/snapshot?store={tok_a_on_cwd}"));
    assert_eq!(st_sw_stale, 403);
    assert!(!body_sw_stale.contains(rep_a1.run_id.as_str()));
    assert!(!body_sw_stale.contains(rep_cwd.run_id.as_str()));

    let (st_cwd_tok, _, body_cwd_tok) =
        http_get(cwd_port, &format!("/api/snapshot?store={tok_cwd}"));
    assert_eq!(st_cwd_tok, 200);
    let v_cwd_tok: Value = serde_json::from_str(&body_cwd_tok).unwrap();
    assert_eq!(v_cwd_tok["store_binding_mode"], "cwd");
    assert_eq!(
        v_cwd_tok["snapshot"]["runs"][0]["run_id"],
        rep_cwd.run_id.as_str()
    );

    let (st_cwd_rec, _, body_cwd_rec) = http_get(cwd_port, "/api/snapshot");
    assert_eq!(st_cwd_rec, 200);
    let v_cwd_rec: Value = serde_json::from_str(&body_cwd_rec).unwrap();
    assert_eq!(v_cwd_rec["store_binding_mode"], "cwd");
    assert_eq!(v_cwd_rec["known_stores_degraded"], true);
    assert_eq!(
        v_cwd_rec["snapshot"]["runs"][0]["run_id"],
        rep_cwd.run_id.as_str()
    );

    assert_eq!(tree_digest_snapshot(&home), snap_cwd_home);
    assert_eq!(tree_digest_snapshot(&store_cwd), snap_cwd_store);

    cwd_srv.shutdown();
    cwd_srv.join();

    // 9. Explicit `--store-root` remains isolated and unaffected by manifest corruption/changes.
    let exp_srv = MonitorWebServer::bind(
        MonitorStoreMode::Explicit(store_a.clone()),
        MonitorServerConfig::default(),
    )
    .unwrap()
    .spawn()
    .unwrap();
    let exp_port = exp_srv.port();
    let (st_exp, _, body_exp) = http_get(exp_port, "/api/snapshot");
    assert_eq!(st_exp, 200);
    let v_exp: Value = serde_json::from_str(&body_exp).unwrap();
    assert_eq!(v_exp["store_binding_mode"], "explicit");
    assert_eq!(v_exp["known_stores"].as_array().unwrap().len(), 0);
    assert_eq!(v_exp["snapshot"]["total_runs"], 2);
    let (st_exp_foreign, _, _) = http_get(exp_port, &format!("/api/snapshot?store={tok_b}"));
    assert_eq!(st_exp_foreign, 403);
    exp_srv.shutdown();
    exp_srv.join();
}

#[test]
fn m38c_multi_root_api_detail_isolation_and_stale_token_rejection() {
    use pairtern::monitor::{
        MONITOR_DISPLAY_AUTHORITY, MONITOR_DISPLAY_SCHEMA, MonitorDisplayKind,
    };
    use pairtern::monitor_storage::monitor_display_path;

    let fx = ScopedDir::new("m38c-multi-detail");
    let home = fx.path().join("home");
    let bare_cwd = fx.path().join("bare-cwd");
    let store_a = fx.path().join("store-a");
    let store_b = fx.path().join("store-b");
    let store_c = fx.path().join("store-c");
    for d in [&home, &bare_cwd, &store_a, &store_b, &store_c] {
        fs::create_dir_all(d).unwrap();
    }

    let rep_a = run_simulation(&store_a, SimulationScenario::Correct, None).unwrap();
    let rep_b = run_simulation(&store_b, SimulationScenario::Correct, None).unwrap();
    let rep_c = run_simulation(&store_c, SimulationScenario::Correct, None).unwrap();

    // Seed bound display_task.json in store_a and store_b with distinct markers.
    for (st, rid, marker) in [
        (&store_a, &rep_a.run_id, "ROOT_A_DISPLAY_TEXT_111"),
        (&store_b, &rep_b.run_id, "ROOT_B_DISPLAY_TEXT_222"),
    ] {
        let run_bytes = fs::read(
            st.join(STORE_DIR_NAME)
                .join(RUNS_DIR_NAME)
                .join(rid.as_str())
                .join(RUN_FILE),
        )
        .unwrap();
        let run_val: Value = serde_json::from_slice(&run_bytes).unwrap();
        let run_sha = compute_sha256_digest(&run_bytes);
        let disp_path = monitor_display_path(st, rid, MonitorDisplayKind::Task);
        fs::create_dir_all(disp_path.parent().unwrap()).unwrap();
        fs::write(
            &disp_path,
            serde_json::to_vec(&json!({
                "schema": MONITOR_DISPLAY_SCHEMA,
                "run_id": rid.as_str(),
                "kind": "task",
                "authority": MONITOR_DISPLAY_AUTHORITY,
                "prepared_by": "Codex",
                "prepared_at": "2026-04-01T12:00:05Z",
                "binding": {
                    "record_file": RUN_FILE,
                    "record_sha256": run_sha.as_str(),
                    "task_id": run_val["task_id"].as_str().unwrap(),
                    "input_digest": run_val["input_digest"].as_str().unwrap()
                },
                "text": marker
            }))
            .unwrap(),
        )
        .unwrap();
    }

    register_known_store_sync(&home, &store_a).unwrap();
    register_known_store_sync(&home, &store_b).unwrap();
    register_known_store_sync(&home, &store_c).unwrap();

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

    let (st_list, _, body_list) = http_get(port, "/api/snapshot");
    assert_eq!(st_list, 200);
    let v_list: Value = serde_json::from_str(&body_list).unwrap();
    let stores = v_list["known_stores"].as_array().unwrap();
    let find_tok = |label: &str| -> String {
        stores.iter().find(|s| s["label"] == label).unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let tok_a = find_tok("store-a");
    let tok_b = find_tok("store-b");
    let tok_c = find_tok("store-c");

    let snap_a_before = tree_digest_snapshot(&store_a);
    let snap_b_before = tree_digest_snapshot(&store_b);
    let snap_home_before = tree_digest_snapshot(&home);

    // 1. Valid detail requests stay isolated per root.
    let (st_aa, _, body_aa) = http_get(
        port,
        &format!("/api/detail?store={tok_a}&run={}&kind=task", rep_a.run_id),
    );
    assert_eq!(st_aa, 200);
    assert!(body_aa.contains("ROOT_A_DISPLAY_TEXT_111"));
    assert!(!body_aa.contains("ROOT_B_DISPLAY_TEXT_222"));

    let (st_bb, _, body_bb) = http_get(
        port,
        &format!("/api/detail?store={tok_b}&run={}&kind=task", rep_b.run_id),
    );
    assert_eq!(st_bb, 200);
    assert!(body_bb.contains("ROOT_B_DISPLAY_TEXT_222"));
    assert!(!body_bb.contains("ROOT_A_DISPLAY_TEXT_111"));

    // 2. Cross-root run probing MUST fail with 404 and zero cross-root leakage.
    let (st_ab, _, body_ab) = http_get(
        port,
        &format!("/api/detail?store={tok_a}&run={}&kind=task", rep_b.run_id),
    );
    assert_eq!(st_ab, 404);
    assert!(!body_ab.contains("ROOT_B_DISPLAY_TEXT_222"));
    assert!(!body_ab.contains(rep_b.run_id.as_str()));

    let (st_ba, _, body_ba) = http_get(
        port,
        &format!("/api/detail?store={tok_b}&run={}&kind=task", rep_a.run_id),
    );
    assert_eq!(st_ba, 404);
    assert!(!body_ba.contains("ROOT_A_DISPLAY_TEXT_111"));

    // Read-only invariant.
    assert_eq!(tree_digest_snapshot(&store_a), snap_a_before);
    assert_eq!(tree_digest_snapshot(&store_b), snap_b_before);
    assert_eq!(tree_digest_snapshot(&home), snap_home_before);

    // 3. Removing store_a from known_stores.json immediately invalidates tok_a on /api/detail.
    write_known_stores_fixture(&home, &[&store_b, &store_c]);
    let (st_a_stale, _, body_a_stale) = http_get(
        port,
        &format!("/api/detail?store={tok_a}&run={}&kind=task", rep_a.run_id),
    );
    assert_eq!(st_a_stale, 403);
    assert_eq!(
        serde_json::from_str::<Value>(&body_a_stale).unwrap()["error"],
        "store_selection_invalid"
    );
    assert!(!body_a_stale.contains("ROOT_A_DISPLAY_TEXT_111"));

    // 4. Deleting store_c on disk immediately rejects tok_c on /api/detail.
    let (st_c_ok, _, _) = http_get(
        port,
        &format!("/api/detail?store={tok_c}&run={}&kind=task", rep_c.run_id),
    );
    assert_eq!(st_c_ok, 200);
    fs::remove_dir_all(&store_c).unwrap();
    let (st_c_gone, _, body_c_gone) = http_get(
        port,
        &format!("/api/detail?store={tok_c}&run={}&kind=task", rep_c.run_id),
    );
    assert_eq!(st_c_gone, 403);
    assert!(!body_c_gone.contains(rep_c.run_id.as_str()));

    // 5. Corrupt manifest rejects tok_b immediately on /api/detail without modifying manifest.
    fs::write(known_stores_path(&home), b"{corrupt").unwrap();
    let (st_b_corr, _, body_b_corr) = http_get(
        port,
        &format!("/api/detail?store={tok_b}&run={}&kind=task", rep_b.run_id),
    );
    assert_eq!(st_b_corr, 403);
    assert!(!body_b_corr.contains("ROOT_B_DISPLAY_TEXT_222"));

    server.shutdown();
    server.join();

    // 6. Explicit mode rejects foreign token on /api/detail.
    let exp_srv = MonitorWebServer::bind(
        MonitorStoreMode::Explicit(store_a.clone()),
        MonitorServerConfig::default(),
    )
    .unwrap()
    .spawn()
    .unwrap();
    let (st_exp_bad, _, body_exp_bad) = http_get(
        exp_srv.port(),
        &format!("/api/detail?store={tok_b}&run={}&kind=task", rep_a.run_id),
    );
    assert_eq!(st_exp_bad, 403);
    assert!(!body_exp_bad.contains("ROOT_A_DISPLAY_TEXT_111"));
    exp_srv.shutdown();
    exp_srv.join();
}
